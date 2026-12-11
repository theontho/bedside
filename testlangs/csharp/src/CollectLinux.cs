// collect_linux.zig: Linux sampler: /proc and /sys through file descriptors
// kept open and re-read with pread, NVML through dlopen, RAPL through the
// vitals-rapl helper. No process is spawned per sample.
using System;
using System.Runtime.InteropServices;

namespace Vitals;

public static unsafe partial class CollectLinux
{
    public const int MaxCores = 256;
    const int MaxItems = 32;
    const ulong RescanNs = 60UL * 1_000_000_000UL;
    const ulong SlowNs = 30UL * 1_000_000_000UL;
    const int UserHz = 100;
    /// CPU frequency and per-core temperatures change slowly and some of their
    /// reads cost an IPI per CPU, so they are read every 5 s and held.
    const ulong MediumNs = 5UL * 1_000_000_000UL;
    const int MaxCoretemps = 128;

    /// A directory entry name. NAME_MAX: any directory entry fits, so a stored
    /// name always compares equal to the name it came from.
    public sealed class Name
    {
        public const int Cap = 255;
        string v = "";
        public int Len => v.Length;
        public static bool Fits(string s) => s.Length <= Cap;
        public void Set(string s) => v = Sys.Utf8Prefix(s, Cap);
        public string Get() => v;
    }

    sealed class DiskState
    {
        public Name Name = new();
        public uint R, W, U;
        public ulong[]? Prev;
        public bool Seen;
    }

    sealed class NetState
    {
        public Name Name = new();
        public Name Kind = new();
        public uint Rx, Tx, Rxt, Txt;
        public ulong[]? Prev;
        public bool Seen;
    }

    sealed class TempState
    {
        public Name Name = new();
        public int Fd = -1;
        public uint Id;
        public long? Last;
    }

    sealed class AmdState
    {
        public Name Dev = new();
        public bool Apu;
        public int Busy = -1, Vram = -1, Gtt = -1, Power = -1, Metrics = -1;
        public ulong VramTotal, GttTotal;
        /// u vram vramt gtt gttt pw cpu soc gfx t
        public uint[] Ids = new uint[10];
        public int Temp = -1;
    }

    /// Latest whole-machine readings for the job tracker.
    public sealed class Shared
    {
        public double DtS;
        /// all-CPU busy time during the last interval
        public double BusyUs;
        public double? PkgW;
        public double?[] GpuW = new double?[Nvml.MaxDevs];
    }

    // ------------------------------------------------------------ libc

    [LibraryImport("libc", SetLastError = true)]
    private static partial int posix_spawn(int* pid, byte* path, void* fileActions, void* attrp, byte** argv, byte** envp);
    [LibraryImport("libc")]
    private static partial int posix_spawn_file_actions_init(void* fa);
    [LibraryImport("libc")]
    private static partial int posix_spawn_file_actions_destroy(void* fa);
    [LibraryImport("libc")]
    private static partial int posix_spawn_file_actions_adddup2(void* fa, int fd, int newfd);
    [LibraryImport("libc")]
    private static partial int posix_spawn_file_actions_addopen(void* fa, int fd, byte* path, int oflag, uint mode);
    [LibraryImport("libc", SetLastError = true)]
    private static partial int waitpid(int pid, int* status, int options);

    public sealed class Rapl
    {
        public enum Mode_ { None, Direct, Helper }
        public Mode_ Mode = Mode_.None;
        public int[] Fds = { -1, -1 };
        public ulong[] Max = { 0, 0 };
        public int Pid = -1;
        public int To = -1;
        public int From = -1;
        public bool Legacy;
        public ulong?[] Prev = { null, null };
        public ulong PrevNs;
        public string Problem = "";

        static readonly string[] ZoneE = { "/sys/class/powercap/intel-rapl:0/energy_uj", "/sys/class/powercap/intel-rapl:0:0/energy_uj" };
        static readonly string[] ZoneM = { "/sys/class/powercap/intel-rapl:0/max_energy_range_uj", "/sys/class/powercap/intel-rapl:0:0/max_energy_range_uj" };

        public void Init()
        {
            if (!Sys.Exists(ZoneE[0]))
            {
                Problem = "no RAPL powercap zone";
                return;
            }
            for (int i = 0; i < 2; i++)
                if (Sys.ReadSmall(ZoneM[i], 32) is string s) Max[i] = Parse.ParseU64(s) ?? 0;
            int fd = Sys.TryOpenRead(ZoneE[0]);
            if (fd >= 0)
            {
                try
                {
                    Sys.PreadAll(fd, new byte[32]);
                    Fds[0] = fd;
                    Fds[1] = Sys.TryOpenRead(ZoneE[1]);
                    Mode = Mode_.Direct;
                    return;
                }
                catch (ZErr) { Sys.Close(fd); }
            }
            SpawnHelper();
        }

        void SpawnHelper()
        {
            var paths = new string?[2];
            if (Sensors.Readlink("/proc/self/exe", 1023) is string exe)
            {
                int slash = exe.LastIndexOf('/');
                if (slash >= 0)
                {
                    string p = exe.Substring(0, slash) + "/vitals-rapl";
                    if (p.Length + 1 <= 1024) paths[0] = p;
                }
            }
            paths[1] = "/usr/local/bin/vitals-rapl";
            foreach (var p in paths)
            {
                if (p == null) continue;
                var z = Libc.Z(p);
                fixed (byte* zp = z) if (Libc.access(zp, 1) != 0) continue; // X_OK
                if (TryHelper(p)) return;
            }
            Problem = "RAPL is root-only; install vitals-rapl with cap_dac_read_search (see README)";
        }

        /// Zig forks and execs; a forked .NET runtime must not run managed
        /// code before exec, so this uses posix_spawn with the same file
        /// actions: stdin and stdout on the pipes, stderr on /dev/null, the
        /// pipe fds close-on-exec, an empty environment.
        bool TryHelper(string path)
        {
            int* pIn = stackalloc int[2];
            int* pOut = stackalloc int[2];
            if (Libc.pipe(pIn) != 0) return false;
            if (Libc.pipe(pOut) != 0)
            {
                Sys.Close(pIn[0]);
                Sys.Close(pIn[1]);
                return false;
            }
            int[] all = { pIn[0], pIn[1], pOut[0], pOut[1] };
            foreach (var fd in all) Libc.fcntl(fd, Libc.F_SETFD, Libc.FD_CLOEXEC);
            var fa = stackalloc byte[256];
            posix_spawn_file_actions_init(fa);
            posix_spawn_file_actions_adddup2(fa, pIn[0], 0);
            posix_spawn_file_actions_adddup2(fa, pOut[1], 1);
            var devnull = Libc.Z("/dev/null");
            var zpath = Libc.Z(path);
            int pid = 0;
            int rc;
            fixed (byte* dn = devnull)
            fixed (byte* pp = zpath)
            {
                posix_spawn_file_actions_addopen(fa, 2, dn, Libc.O_WRONLY, 0);
                byte** argv = stackalloc byte*[2];
                argv[0] = pp;
                argv[1] = null;
                byte** envp = stackalloc byte*[1];
                envp[0] = null;
                rc = posix_spawn(&pid, pp, fa, null, argv, envp);
            }
            posix_spawn_file_actions_destroy(fa);
            if (rc != 0)
            {
                foreach (var fd in all) Sys.Close(fd);
                return false;
            }
            Sys.Close(pIn[0]);
            Sys.Close(pOut[1]);
            Pid = pid;
            To = pIn[1];
            From = pOut[0];
            var first = ReadLine(128);
            if (first == null)
            {
                StopHelper();
                return false;
            }
            if (Parse.ParseU64(first) == null)
            {
                StopHelper();
                return false;
            }
            // probe the extended request; a legacy helper answers with one number
            var resp = Request();
            if (resp == null)
            {
                StopHelper();
                return false;
            }
            Legacy = Parse.Fields(resp).Count < 4;
            Mode = Mode_.Helper;
            return true;
        }

        readonly byte[] lineBuf = new byte[128];

        string? ReadLine(int cap)
        {
            int n = 0;
            fixed (byte* b = lineBuf)
            {
                while (n < cap)
                {
                    var pfd = new PollFd { fd = From, events = Libc.POLLIN };
                    if (Libc.poll(&pfd, 1, 500) <= 0) return null;
                    nint k = Libc.read(From, b + n, cap - n);
                    if (k <= 0) return null;
                    n += (int)k;
                    int nl = Array.IndexOf(lineBuf, (byte)'\n', 0, n);
                    if (nl >= 0) return B.Trim(B.FromBytes(lineBuf, 0, nl), " \r");
                }
            }
            return null;
        }

        static readonly byte[] zReq = { (byte)'z', (byte)'\n' };

        string? Request()
        {
            try { Sys.WriteAll(To, zReq); }
            catch (ZErr) { return null; }
            return ReadLine(128);
        }

        void StopHelper()
        {
            if (To >= 0) Sys.Close(To);
            if (From >= 0) Sys.Close(From);
            To = -1;
            From = -1;
            if (Pid > 0)
            {
                Libc.kill(Pid, Libc.SIGTERM);
                int st = 0;
                waitpid(Pid, &st, 0);
            }
            Pid = -1;
            Mode = Mode_.None;
        }

        public void Deinit()
        {
            if (Mode == Mode_.Helper) StopHelper();
            foreach (var fd in Fds) if (fd >= 0) Sys.Close(fd);
        }

        readonly byte[] numBuf = new byte[32];

        /// Current (pkg, core) energy counters in microjoules.
        ulong?[] Read()
        {
            var o = new ulong?[2];
            switch (Mode)
            {
                case Mode_.None: break;
                case Mode_.Direct:
                    for (int i = 0; i < 2; i++)
                    {
                        if (Fds[i] < 0) continue;
                        int n;
                        try { n = Sys.PreadAll(Fds[i], numBuf); }
                        catch (ZErr) { continue; }
                        o[i] = Parse.ParseU64(B.Trim(B.FromBytes(numBuf, 0, n), " \n"));
                    }
                    break;
                case Mode_.Helper:
                    var resp = Request();
                    if (resp == null)
                    {
                        StopHelper();
                        Problem = "vitals-rapl helper stopped answering";
                        return o;
                    }
                    o = ParseHelperReply(resp, Legacy, Max);
                    break;
            }
            return o;
        }

        /// "<pkg_uj> <core_uj> <pkg_max> <core_max>" ("-" if absent; a legacy
        /// helper sends only pkg). Each token is read in place, so a missing
        /// core max never takes the package's.
        public static ulong?[] ParseHelperReply(string resp, bool legacy, ulong[] max)
        {
            var f = Parse.Fields(resp);
            int fi = 0;
            string Next() => fi < f.Count ? f[fi++] : "-";
            var o = new ulong?[] { Parse.ParseU64(Next()), null };
            if (legacy) return o;
            o[1] = Parse.ParseU64(Next());
            for (int i = 0; i < max.Length; i++)
            {
                var v = Parse.ParseU64(Next());
                if (max[i] == 0) max[i] = v ?? 0;
            }
            return o;
        }

        /// Watts for (pkg, core) since the previous call.
        public double?[] Watts(ulong nowNs)
        {
            var e = Read();
            var o = new double?[2];
            double dt = (double)unchecked(nowNs - PrevNs) / 1e9;
            for (int i = 0; i < 2; i++)
            {
                if (e[i] is ulong cur && Prev[i] is ulong p && dt > 0.05)
                {
                    ulong d = Parse.WrapDelta(cur, p, Max[i]);
                    o[i] = (double)d / 1e6 / dt;
                }
                Prev[i] = e[i];
            }
            PrevNs = nowNs;
            return o;
        }
    }

    /// The fixed series ids (Zig's anonymous `id` struct).
    sealed class Ids
    {
        public uint Cpu, Usr, Sys, Iow, Nice, Load1, Load5, Load15, Mhz, Run, Blk, Forks;
        public uint[] Psi = new uint[6];
        public uint Mtotal, Mavail, Mused, Mcache, Mfree, Mwired, Mapp, Swused, Swtotal, Swin, Swout, Majflt, Zorig, Zmem, Arc, Archit, Pkg, Core, Procs;
        public uint[] Ag = new uint[3];
    }

    public sealed class Linux : Collector
    {
        readonly Series.Registry reg;
        byte[] buf;
        ulong[][] coresPrev;
        ulong[][] coresCur;
        int ncores;
        ulong[]? totalPrev;
        ulong? forksPrev;
        ulong prevNs;
        int fdStat = -1, fdLoad = -1, fdMem = -1, fdVm = -1, fdDisk = -1, fdNet = -1;
        readonly int[] fdPsi = { -1, -1, -1 };
        readonly ulong?[][] psiPrev = { new ulong?[2], new ulong?[2], new ulong?[2] };
        Parse.VmStat? vmPrev;
        int fdArc = -1;
        Parse.Arc? arcPrev;
        readonly int[] zram = { -1, -1, -1, -1, -1, -1, -1, -1 };
        int nzram;
        readonly DiskState[] disks = new DiskState[MaxItems];
        int ndisks;
        readonly NetState[] nets = new NetState[MaxItems];
        int nnets;
        readonly TempState[] temps = new TempState[MaxItems];
        int ntemps;
        readonly AmdState[] amd = new AmdState[4];
        int namd;
        Nvml? nv;
        readonly uint[][] nvIds = new uint[Nvml.MaxDevs][];
        readonly double?[][] nvSlow = new double?[Nvml.MaxDevs][];
        ulong lastSlowDev;
        ulong nvPaged;
        public readonly Rapl Rapl_ = new();
        ulong lastScan;
        ulong lastSlow;
        readonly Fs fs = new();
        readonly Name cpuName = new();
        long? bootTime;
        // CPU frequency: scaling_cur_freq per CPU (kHz), else /proc/cpuinfo
        readonly int[] freqFds = new int[MaxCores];
        int nfreq;
        int fdCpuinfo = -1;
        double? mhzLast;
        ulong lastMedium;
        // Intel coretemp "Core K" sensors mapped to logical CPUs (t.c.N)
        readonly int[] ctFds = new int[MaxCoretemps];
        int nct;
        readonly long?[] ctLast = new long?[MaxCoretemps];
        readonly short[] ctOfCpu = new short[MaxCores];
        readonly uint[] ctIds = new uint[MaxCores];
        bool ctScanned;
        /// every hwmon reading: the sensors panel (on demand), t.board and fan.N
        public readonly Sensors.Hwmon Hw = new();
        uint? boardId;
        readonly uint[] fanIds = new uint[16];
        readonly ushort[] fanItems = new ushort[16];
        int nfans;
        uint? battId;
        readonly byte[] battBuf = new byte[2048];
        readonly Ids id = new();
        readonly uint[] coreIds = new uint[MaxCores];

        public override Nvml? Nv => nv;

        public Linux(Series.Registry reg)
        {
            this.reg = reg;
            buf = new byte[256 * 1024];
            coresPrev = NewCores();
            coresCur = NewCores();
            Array.Fill(freqFds, -1);
            Array.Fill(ctFds, -1);
            Array.Fill(ctOfCpu, (short)-1);
            for (int i = 0; i < Nvml.MaxDevs; i++)
            {
                nvIds[i] = new uint[12];
                nvSlow[i] = new double?[3];
            }
            fdStat = Sys.TryOpenRead("/proc/stat");
            fdLoad = Sys.TryOpenRead("/proc/loadavg");
            fdMem = Sys.TryOpenRead("/proc/meminfo");
            fdVm = Sys.TryOpenRead("/proc/vmstat");
            fdDisk = Sys.TryOpenRead("/proc/diskstats");
            fdNet = Sys.TryOpenRead("/proc/net/dev");
            fdPsi[0] = Sys.TryOpenRead("/proc/pressure/cpu");
            fdPsi[1] = Sys.TryOpenRead("/proc/pressure/memory");
            fdPsi[2] = Sys.TryOpenRead("/proc/pressure/io");
            fdArc = Sys.TryOpenRead("/proc/spl/kstat/zfs/arcstats");
            RegisterFixed();
            ReadCpuName();
            OpenFreq();
            nv = Nvml.Load();
            if (nv != null)
            {
                _ = nv.Read(0, true);
                nvPaged = Nvml.PageOutInitMemory();
                string[] names = { "u", "mu", "mem", "memt", "pw", "pl", "t", "sm", "mclk", "thr", "fan", "ps" };
                uint[] scales = { 1, 1, 1, 1, 10, 1, 1, 1, 1, 1, 1, 1 };
                for (int i = 0; i < nv.N; i++)
                    for (int k = 0; k < names.Length; k++)
                        nvIds[i][k] = Fs.AddFmt(reg, scales[k], "g" + i + "." + names[k]);
            }
            Rapl_.Init();
            if (Rapl_.Mode != Rapl.Mode_.None)
            {
                id.Pkg = reg.Add("p.pkg", 10);
                id.Core = reg.Add("p.core", 10);
            }
            Rescan();
            lastScan = Sys.MonoNs();
        }

        static ulong[][] NewCores()
        {
            var c = new ulong[MaxCores][];
            for (int i = 0; i < MaxCores; i++) c[i] = new ulong[8];
            return c;
        }

        public override void Dispose()
        {
            Rapl_.Deinit();
            Hw.Dispose();
        }

        void RegisterFixed()
        {
            var r = reg;
            id.Cpu = r.Add("cpu", 10);
            id.Usr = r.Add("cpu.usr", 1);
            id.Sys = r.Add("cpu.sys", 1);
            id.Iow = r.Add("cpu.iow", 1);
            id.Nice = r.Add("cpu.nice", 1);
            id.Load1 = r.Add("load1", 100);
            id.Load5 = r.Add("load5", 100);
            id.Load15 = r.Add("load15", 100);
            id.Run = r.Add("procs.run", 1);
            id.Blk = r.Add("procs.blk", 1);
            id.Forks = r.Add("forks", 1);
            string[] pn = { "psi.cpu", "psi.cpu.f", "psi.mem", "psi.mem.f", "psi.io", "psi.io.f" };
            for (int i = 0; i < pn.Length; i++) id.Psi[i] = r.Add(pn[i], 1);
            id.Mtotal = r.Add("mem.total", 1);
            id.Mavail = r.Add("mem.avail", 1);
            id.Mused = r.Add("mem.used", 1);
            id.Mcache = r.Add("mem.cache", 1);
            id.Mfree = r.Add("mem.free", 1);
            id.Mwired = r.Add("mem.wired", 1);
            id.Mapp = r.Add("mem.app", 1);
            id.Swused = r.Add("swap.used", 1);
            id.Swtotal = r.Add("swap.total", 1);
            id.Swin = r.Add("swap.in", 1);
            id.Swout = r.Add("swap.out", 1);
            id.Majflt = r.Add("majflt", 1);
            id.Procs = r.Add("procs", 1);
            id.Ag[0] = r.Add("ag.claude", 1);
            id.Ag[1] = r.Add("ag.codex", 1);
            id.Ag[2] = r.Add("ag.node", 1);
            if (fdArc >= 0)
            {
                id.Arc = r.Add("arc.size", 1);
                id.Archit = r.Add("arc.hit", 1);
            }
        }

        void OpenFreq()
        {
            for (int i = 0; i < MaxCores; i++)
            {
                int fd = Sys.TryOpenRead("/sys/devices/system/cpu/cpu" + i + "/cpufreq/scaling_cur_freq");
                if (fd < 0) break;
                freqFds[i] = fd;
                nfreq++;
            }
            if (nfreq == 0)
            {
                fdCpuinfo = Sys.TryOpenRead("/proc/cpuinfo");
                if (fdCpuinfo < 0) return;
            }
            id.Mhz = reg.Add("cpu.mhz", 1);
        }

        double? ReadMhz()
        {
            if (nfreq > 0)
            {
                double sum = 0;
                int n = 0;
                for (int i = 0; i < nfreq; i++)
                {
                    if (ReadNum(freqFds[i]) is not ulong v) continue;
                    sum += v;
                    n++;
                }
                return n > 0 ? sum / n / 1000 : null;
            }
            var text = ReadFd(fdCpuinfo);
            if (text == null) return null;
            return Parse.ParseCpuinfoMhz(text);
        }

        /// Map coretemp "Core K" inputs of package P to the logical CPUs whose
        /// topology says (package P, core K). AMD k10temp has no per-core value.
        void ScanCoreTemps(string hw)
        {
            // package index from the device name "coretemp.P"
            uint pkg = 0;
            string dl = "/sys/class/hwmon/" + hw + "/device";
            if (dl.Length + 1 > 256) return;
            if (Sensors.Readlink(dl, 128) is string target)
            {
                string bse = target.Substring(target.LastIndexOf('/') + 1);
                int dot = bse.LastIndexOf('.');
                if (dot >= 0) pkg = B.ParseU32(bse.Substring(dot + 1)) ?? 0;
            }
            for (int k = 1; k < 256; k++)
            {
                string lp = "/sys/class/hwmon/" + hw + "/temp" + k + "_label";
                if (lp.Length + 1 > 256) break;
                string? label = Sys.ReadSmall(lp, 32);
                if (label == null)
                {
                    if (k > 2) break;
                    continue;
                }
                if (Parse.CoreLabel(label) is not uint core) continue;
                if (nct == MaxCoretemps) return;
                string ip = "/sys/class/hwmon/" + hw + "/temp" + k + "_input";
                if (ip.Length + 1 > 256) continue;
                int fd = Sys.TryOpenRead(ip);
                if (fd < 0) continue;
                int slot = nct;
                ctFds[slot] = fd;
                nct++;
                for (int cpu = 0; cpu < MaxCores; cpu++)
                {
                    var topo = Parse.ReadCpuTopo("/sys/devices/system/cpu", cpu);
                    if (topo == null) break;
                    if (topo.Core != core || topo.Pkg != pkg) continue;
                    ctOfCpu[cpu] = (short)slot;
                    ctIds[cpu] = Fs.AddFmt(reg, 1, "t.c." + cpu);
                }
            }
        }

        void ReadCpuName()
        {
            int sfd = Sys.TryOpenRead("/proc/stat");
            if (sfd >= 0)
            {
                // btime comes after the per-CPU and intr lines: read it whole
                try
                {
                    if (ReadFd(sfd) is string text) bootTime = Parse.ParseBtime(text);
                }
                finally { Sys.Close(sfd); }
            }
            int fd = Sys.TryOpenRead("/proc/cpuinfo");
            if (fd < 0) return;
            string ctext;
            try
            {
                var b = new byte[16384];
                int n;
                try { n = Sys.PreadAll(fd, b); }
                catch (ZErr) { return; }
                ctext = B.FromBytes(b, 0, n);
            }
            finally { Sys.Close(fd); }
            foreach (var line in Parse.Lines(ctext))
            {
                if (!B.StartsWith(line, "model name")) continue;
                int colon = line.IndexOf(':');
                if (colon < 0) continue;
                cpuName.Set(CleanCpuName(B.Trim(line.Substring(colon + 1), " "), 48));
                return;
            }
            cpuName.Set("CPU");
        }

        // ------------------------------------------------------------ discovery

        void Rescan()
        {
            ScanDisks();
            ScanNets();
            ScanTemps();
            ctScanned = true; // coretemp inputs are fixed; map them once
            ScanZram();
            ScanAmd();
            ScanSensors();
        }

        /// Board temperatures and chassis fans become series (t.board, fan.N);
        /// a battery gives p.batt. The rest of hwmon is read only for the panel.
        void ScanSensors()
        {
            Hw.Scan();
            Hw.ScanNs = Sys.MonoNs();
            nfans = 0;
            for (int i = 0; i < Hw.Items.Count; i++)
            {
                var it = Hw.Items[i];
                if (it.Board && boardId == null)
                {
                    try { boardId = reg.Add("t.board", 1); } catch (ZErr) { boardId = null; }
                }
                if (it.Kind == Sensors.Kind.Fan && it.Group == "fans" && nfans < fanIds.Length)
                {
                    try { fanIds[nfans] = Fs.AddFmt(reg, 1, "fan." + nfans); }
                    catch (ZErr) { continue; }
                    fanItems[nfans] = (ushort)i;
                    nfans++;
                }
            }
            if (battId == null && Sensors.LinuxBattery(battBuf) != null)
            {
                try { battId = reg.Add("batt.w", 10); } catch (ZErr) { battId = null; }
            }
        }

        /// Sensor list for the sensors panel (see docs/PROTOCOL.md, `N`).
        public override void SensorList(Codec.Buf output, Series.Sample s)
        {
            Hw.RefreshAll(Sys.MonoNs());
            Hw.Write(output);
            if (Rapl_.Mode != Rapl.Mode_.None)
            {
                Sensors.WriteRow(output, "cpu", "CPU package", "W", Sval(reg, s, id.Pkg), null);
                Sensors.WriteRow(output, "cpu", "CPU cores", "W", Sval(reg, s, id.Core), null);
            }
            if (nv != null)
            {
                for (int i = 0; i < nv.N; i++)
                {
                    var ids = nvIds[i];
                    string name = nv.DevName(i);
                    string Lb(string suffix, string fallback)
                    {
                        string t = name + suffix;
                        return t.Length > 96 ? fallback : t;
                    }
                    Sensors.WriteRow(output, "gpu", Lb(" temperature", "GPU temperature"), "C", Sval(reg, s, ids[6]), null);
                    Sensors.WriteRow(output, "gpu", Lb(" fan", "GPU fan"), "%", Sval(reg, s, ids[10]), 100);
                    Sensors.WriteRow(output, "gpu", Lb(" power", "GPU power"), "W", Sval(reg, s, ids[4]), Sval(reg, s, ids[5]));
                }
            }
            for (int i = 0; i < namd; i++)
            {
                var a = amd[i];
                if (!a.Apu) continue;
                Sensors.WriteRow(output, "power", "APU package", "W", Sval(reg, s, a.Ids[5]), null);
                Sensors.WriteRow(output, "power", "APU CPU", "W", Sval(reg, s, a.Ids[6]), null);
                Sensors.WriteRow(output, "power", "APU SoC", "W", Sval(reg, s, a.Ids[7]), null);
                Sensors.WriteRow(output, "power", "APU GFX", "W", Sval(reg, s, a.Ids[8]), null);
            }
            if (Sensors.LinuxBattery(battBuf) is Sensors.Battery b) b.Write(output);
        }

        static readonly string[] DiskSkip = { "loop", "ram", "zram", "dm-", "md", "sr", "fd", "nbd" };

        void ScanDisks()
        {
            var ents = Sys.ListDir("/sys/block");
            if (ents == null) return;
            for (int i = 0; i < ndisks; i++) disks[i].Seen = false;
            foreach (var name in ents)
            {
                bool bad = false;
                foreach (var p in DiskSkip) if (B.StartsWith(name, p)) bad = true;
                if (bad || !Name.Fits(name)) continue;
                string dev = "/sys/block/" + name + "/device";
                if (dev.Length + 1 > 256) continue;
                if (!Sys.Exists(dev)) continue;
                var d = FindDisk(name);
                if (d == null)
                {
                    if (ndisks == MaxItems) continue;
                    d = new DiskState();
                    disks[ndisks] = d;
                    d.Name.Set(name);
                    d.R = Fs.AddFmt(reg, 1, "d." + name + ".r");
                    d.W = Fs.AddFmt(reg, 1, "d." + name + ".w");
                    d.U = Fs.AddFmt(reg, 1, "d." + name + ".u");
                    ndisks++;
                }
                d.Seen = true;
            }
        }

        DiskState? FindDisk(string name)
        {
            for (int i = 0; i < ndisks; i++) if (disks[i].Name.Get() == name) return disks[i];
            return null;
        }

        void ScanNets()
        {
            var ents = Sys.ListDir("/sys/class/net");
            if (ents == null) return;
            for (int i = 0; i < nnets; i++) nets[i].Seen = false;
            foreach (var name in ents)
            {
                if (!Name.Fits(name)) continue;
                string kind;
                if (B.StartsWith(name, "tailscale")) kind = "tailscale";
                else if (B.StartsWith(name, "wg")) kind = "vpn";
                else
                {
                    string dp = "/sys/class/net/" + name + "/device";
                    if (dp.Length + 1 > 256) continue;
                    if (!Sys.Exists(dp)) continue;
                    string wp = "/sys/class/net/" + name + "/wireless";
                    if (wp.Length + 1 > 256) continue;
                    bool wireless = Sys.Exists(wp);
                    if (!wireless)
                    {
                        string pp = "/sys/class/net/" + name + "/phy80211";
                        if (pp.Length + 1 > 256) continue;
                        wireless = Sys.Exists(pp);
                    }
                    kind = wireless ? "wifi" : "ether";
                }
                var n = FindNet(name);
                if (n == null)
                {
                    if (nnets == MaxItems) continue;
                    n = new NetState();
                    nets[nnets] = n;
                    n.Name.Set(name);
                    n.Kind.Set(kind);
                    n.Rx = Fs.AddFmt(reg, 1, "n." + name + ".rx");
                    n.Tx = Fs.AddFmt(reg, 1, "n." + name + ".tx");
                    n.Rxt = Fs.AddFmt(reg, 1, "n." + name + ".rxtot");
                    n.Txt = Fs.AddFmt(reg, 1, "n." + name + ".txtot");
                    nnets++;
                }
                n.Seen = true;
            }
        }

        NetState? FindNet(string name)
        {
            for (int i = 0; i < nnets; i++) if (nets[i].Name.Get() == name) return nets[i];
            return null;
        }

        void AddTemp(string name, string path)
        {
            if (!Name.Fits(name)) return;
            for (int i = 0; i < ntemps; i++) if (temps[i].Name.Get() == name) return;
            if (ntemps == MaxItems) return;
            int fd = Sys.TryOpenRead(path);
            if (fd < 0) return;
            var t = new TempState { Fd = fd };
            temps[ntemps] = t;
            t.Name.Set(name);
            t.Id = Fs.AddFmt(reg, 1, "t." + name);
            ntemps++;
        }

        void ScanTemps()
        {
            var ents = Sys.ListDir("/sys/class/hwmon");
            if (ents == null) return;
            int nvmeN = 0;
            foreach (var hw in ents)
            {
                string np = "/sys/class/hwmon/" + hw + "/name";
                if (np.Length + 1 > 256) continue;
                string? name = Sys.ReadSmall(np, 64);
                if (name == null) continue;
                string ip = "/sys/class/hwmon/" + hw + "/temp1_input";
                bool ipOk = ip.Length + 1 <= 256;
                if (name == "k10temp" || name == "zenpower")
                {
                    if (!ipOk) continue;
                    AddTemp("cpu", ip);
                }
                else if (name == "coretemp")
                {
                    if (!ipOk) continue;
                    AddTemp("cpu", ip);
                    if (!ctScanned) ScanCoreTemps(hw);
                }
                else if (name == "nvme")
                {
                    string devName = "";
                    string link = "/sys/class/hwmon/" + hw + "/device";
                    if (link.Length + 1 > 256) continue;
                    if (Sensors.Readlink(link, 256) is string target) devName = target.Substring(target.LastIndexOf('/') + 1);
                    string key;
                    if (B.StartsWith(devName, "nvme")) key = devName;
                    else
                    {
                        key = "nvme" + nvmeN;
                        if (key.Length > 32) continue;
                    }
                    nvmeN++;
                    if (!ipOk) continue;
                    AddTemp(key, ip);
                }
                else if (name == "drivetemp")
                {
                    string bdir = "/sys/class/hwmon/" + hw + "/device/block";
                    if (bdir.Length > 256) continue;
                    var bit = Sys.ListDir(bdir);
                    if (bit == null || bit.Count == 0) continue;
                    string disk = bit[0];
                    if (disk.Length > 48) continue;
                    if (!ipOk) continue;
                    AddTemp(disk, ip);
                }
            }
        }

        void ScanZram()
        {
            if (nzram > 0) return;
            var ents = Sys.ListDir("/sys/block");
            if (ents == null) return;
            foreach (var name in ents)
            {
                if (!B.StartsWith(name, "zram") || nzram == zram.Length) continue;
                string p = "/sys/block/" + name + "/mm_stat";
                if (p.Length + 1 > 256) continue;
                int fd = Sys.TryOpenRead(p);
                if (fd < 0) continue;
                zram[nzram] = fd;
                nzram++;
            }
            if (nzram > 0)
            {
                id.Zorig = reg.Add("zram.orig", 1);
                id.Zmem = reg.Add("zram.mem", 1);
            }
        }

        static int OpenOr(string path, int cap)
        {
            if (path.Length + 1 > cap) return -2; // the path did not fit: Zig's `catch continue`
            return Sys.TryOpenRead(path);
        }

        void ScanAmd()
        {
            if (namd > 0) return;
            var ents = Sys.ListDir("/sys/class/drm");
            if (ents == null) return;
            foreach (var card in ents)
            {
                if (!B.StartsWith(card, "card") || card.IndexOf('-') >= 0) continue;
                if (namd == amd.Length) break;
                string vp = "/sys/class/drm/" + card + "/device/vendor";
                if (vp.Length + 1 > 256) continue;
                string? vendor = Sys.ReadSmall(vp, 64);
                if (vendor == null || vendor != "0x1002") continue;
                var a = new AmdState();
                amd[namd] = a;
                string dev = "/sys/class/drm/" + card + "/device";
                if (dev.Length > 128) continue;
                a.Dev.Set(dev);
                int fd;
                if ((fd = OpenOr(dev + "/gpu_busy_percent", 256)) == -2) continue;
                a.Busy = fd;
                if ((fd = OpenOr(dev + "/mem_info_vram_used", 256)) == -2) continue;
                a.Vram = fd;
                if ((fd = OpenOr(dev + "/mem_info_gtt_used", 256)) == -2) continue;
                a.Gtt = fd;
                if ((fd = OpenOr(dev + "/gpu_metrics", 256)) == -2) continue;
                a.Metrics = fd;
                string vt = dev + "/mem_info_vram_total";
                if (vt.Length + 1 > 256) continue;
                if (Sys.ReadSmall(vt, 64) is string s1) a.VramTotal = Parse.ParseU64(s1) ?? 0;
                string gt = dev + "/mem_info_gtt_total";
                if (gt.Length + 1 > 256) continue;
                if (Sys.ReadSmall(gt, 64) is string s2) a.GttTotal = Parse.ParseU64(s2) ?? 0;
                a.Apu = a.VramTotal <= 2UL << 30;
                // hwmon power + temp
                string hdir = dev + "/hwmon";
                if (hdir.Length > 160) continue;
                var hit = Sys.ListDir(hdir);
                if (hit != null && hit.Count > 0)
                {
                    string h = hit[0];
                    if ((fd = OpenOr(hdir + "/" + h + "/power1_average", 256)) == -2) continue;
                    if (fd < 0 && (fd = OpenOr(hdir + "/" + h + "/power1_input", 256)) == -2) continue;
                    a.Power = fd;
                    if ((fd = OpenOr(hdir + "/" + h + "/temp1_input", 256)) == -2) continue;
                    a.Temp = fd;
                }
                int i = namd;
                string[] names = { "u", "vram", "vramt", "gtt", "gttt", "pw", "", "", "", "t" };
                for (int k = 0; k < names.Length; k++)
                {
                    if (names[k].Length == 0) continue;
                    a.Ids[k] = Fs.AddFmt(reg, k == 5 ? 10u : 1u, "a" + i + "." + names[k]);
                }
                if (a.Apu)
                {
                    a.Ids[5] = reg.Add("p.apu", 10);
                    a.Ids[6] = reg.Add("p.apu.cpu", 10);
                    a.Ids[7] = reg.Add("p.apu.soc", 10);
                    a.Ids[8] = reg.Add("p.apu.gfx", 10);
                }
                namd++;
            }
        }

        // ------------------------------------------------------------ sampling

        /// Read a whole /proc or /sys file; the buffer grows (up to 64 MiB)
        /// rather than cutting a long file such as /proc/stat on many cores.
        string? ReadFd(int fd)
        {
            if (fd < 0) return null;
            while (true)
            {
                int n;
                try { n = Sys.PreadAll(fd, buf); }
                catch (ZErr) { return null; }
                if (n < buf.Length || buf.Length >= 64 << 20) return B.FromBytes(buf, 0, n);
                buf = new byte[buf.Length * 2];
            }
        }

        [ThreadStatic] static byte[]? numBuf;

        static ulong? ReadNum(int fd)
        {
            if (fd < 0) return null;
            var b = numBuf ??= new byte[64];
            int n;
            try { n = Sys.PreadAll(fd, b); }
            catch (ZErr) { return null; }
            return Parse.ParseU64(B.Trim(B.FromBytes(b, 0, n), " \n"));
        }

        static long? ReadSigned(int fd)
        {
            if (fd < 0) return null;
            var b = numBuf ??= new byte[64];
            int n;
            try { n = Sys.PreadAll(fd, b); }
            catch (ZErr) { return null; }
            return Parse.ParseI64(B.FromBytes(b, 0, n));
        }

        public static bool Profile;
        public static ulong[] ProfNs = new ulong[12];

        static void Mark(int slot, ref ulong t0)
        {
            if (!Profile) return;
            ulong t = Sys.MonoNs();
            ProfNs[slot] += t - t0;
            t0 = t;
        }

        static long Mib(ulong kb) => (long)(Z.SatAddU(kb, 512) / 1024);

        readonly byte[] metricsBuf = new byte[512];

        public override void Sample(Series.Sample s)
        {
            ulong nowNs = Sys.MonoNs();
            ulong pt = nowNs;
            if (nowNs - lastScan >= RescanNs)
            {
                try { Rescan(); } catch (ZErr) { }
                lastScan = nowNs;
            }
            bool havePrev = prevNs != 0;
            double dt = havePrev ? (double)(nowNs - prevNs) / 1e9 : 0;
            Shared.DtS = dt;
            // a failed /proc/stat read must not leave the last busy figure to be
            // counted again in job energy
            Shared.BusyUs = 0;

            // CPU
            if (ReadFd(fdStat) is string stext)
            {
                var st = Parse.ParseStat(stext, coresCur);
                if (st.Ncores != ncores)
                {
                    for (int i = ncores; i < st.Ncores; i++) coreIds[i] = Fs.AddFmt(reg, 1, "c." + i);
                }
                if (totalPrev is ulong[] p && Parse.CpuSplit_(p, st.Total) is Parse.CpuSplit sp)
                {
                    s.SetF(id.Cpu, 10, sp.Busy);
                    s.SetF(id.Usr, 1, sp.Usr);
                    s.SetF(id.Sys, 1, sp.Sys);
                    s.SetF(id.Iow, 1, sp.Iow);
                    s.SetF(id.Nice, 1, sp.Nice);
                    double busyTicks = 0;
                    for (int k = 0; k < 8; k++)
                    {
                        if (k == 3 || k == 4) continue;
                        busyTicks += Z.SatSubU(st.Total[k], p[k]);
                    }
                    Shared.BusyUs = busyTicks * (1e6 / UserHz);
                }
                if (st.Ncores == ncores)
                {
                    for (int i = 0; i < st.Ncores; i++)
                        if (Parse.CpuSplit_(coresPrev[i], coresCur[i]) is Parse.CpuSplit c) s.SetF(coreIds[i], 1, c.Busy);
                }
                totalPrev = st.Total;
                ncores = st.Ncores;
                (coresPrev, coresCur) = (coresCur, coresPrev);
                s.Set(id.Run, ToI64(st.ProcsRunning));
                s.Set(id.Blk, ToI64(st.ProcsBlocked));
                if (forksPrev is ulong fp && dt > 0) s.SetF(id.Forks, 1, Parse.Sig(Z.SatSubU(st.Forks, fp) / dt, 2));
                forksPrev = st.Forks;
            }
            if (ReadFd(fdLoad) is string ltext && Parse.ParseLoad(ltext) is double[] lv)
            {
                s.SetF(id.Load1, 100, lv[0]);
                s.SetF(id.Load5, 100, lv[1]);
                s.SetF(id.Load15, 100, lv[2]);
            }
            Mark(5, ref pt);

            // PSI: % of the interval stalled (exact, from the total= counters)
            for (int k = 0; k < 3; k++)
            {
                var text = ReadFd(fdPsi[k]);
                if (text == null) continue;
                var pr = Parse.ParsePressure(text);
                var cur = new[] { pr.SomeUs, pr.FullUs };
                for (int j = 0; j < 2; j++)
                {
                    if (cur[j] is ulong v && psiPrev[k][j] is ulong pv && dt > 0)
                        s.SetF(id.Psi[k * 2 + j], 1, Math.Min(100, Z.SatSubU(v, pv) / (dt * 1e4)));
                    psiPrev[k][j] = cur[j];
                }
            }

            Mark(6, ref pt);
            // memory
            Parse.MemInfo? meminfo = null;
            if (ReadFd(fdMem) is string mtext)
            {
                var m = Parse.ParseMeminfo(mtext);
                meminfo = m;
                s.Set(id.Mtotal, Mib(m.Total));
                s.Set(id.Mavail, Mib(m.Available));
                s.Set(id.Mused, Mib(Z.SatSubU(m.Total, m.Available)));
                s.Set(id.Mcache, Mib(Z.SatAddU(Z.SatAddU(m.Buffers, m.Cached), m.Sreclaimable)));
                s.Set(id.Swtotal, Mib(m.SwapTotal));
                s.Set(id.Swused, Mib(Z.SatSubU(m.SwapTotal, m.SwapFree)));
                s.Set(id.Mfree, Mib(m.Free));
                s.Set(id.Mwired, Mib(m.Wired()));
            }
            if (ReadFd(fdVm) is string vtext)
            {
                var v = Parse.ParseVmstat(vtext);
                if (vmPrev is Parse.VmStat p && dt > 0)
                {
                    s.SetF(id.Swin, 1, Parse.Sig(Z.SatSubU(v.Pswpin, p.Pswpin) / dt, 2));
                    s.SetF(id.Swout, 1, Parse.Sig(Z.SatSubU(v.Pswpout, p.Pswpout) / dt, 2));
                    s.SetF(id.Majflt, 1, Parse.Sig(Z.SatSubU(v.Pgmajfault, p.Pgmajfault) / dt, 2));
                }
                vmPrev = v;
            }
            ulong zramKb = 0;
            if (nzram > 0)
            {
                ulong orig = 0, used = 0;
                for (int i = 0; i < nzram; i++)
                {
                    var text = ReadFd(zram[i]);
                    if (text == null) continue;
                    if (Parse.ParseMmStat(text) is not ulong[] mm) continue;
                    orig = Z.SatAddU(orig, mm[0]);
                    used = Z.SatAddU(used, mm[2]);
                }
                s.Set(id.Zorig, (long)(orig >> 20));
                s.Set(id.Zmem, (long)(used >> 20));
                zramKb = used >> 10;
            }
            // app = used - wired - compressed (zram), as macOS splits it
            if (meminfo is Parse.MemInfo mi)
                s.Set(id.Mapp, (long)(Z.SatAddU(Z.SatSubU(Z.SatSubU(Z.SatSubU(mi.Total, mi.Available), mi.Wired()), zramKb), 512) / 1024));
            if (fdArc >= 0 && ReadFd(fdArc) is string atext)
            {
                var a = Parse.ParseArcstats(atext);
                s.Set(id.Arc, (long)(a.Size >> 20));
                if (arcPrev is Parse.Arc p)
                {
                    ulong h = Z.SatSubU(a.Hits, p.Hits);
                    ulong m = Z.SatSubU(a.Misses, p.Misses);
                    if (Z.SatAddU(h, m) > 0) s.SetF(id.Archit, 1, 100 * (double)h / Z.SatAddU(h, m));
                }
                arcPrev = a;
            }

            Mark(7, ref pt);
            // disks
            if (ReadFd(fdDisk) is string dtext)
            {
                var it = Parse.Diskstats(dtext);
                while (it.Next() is Parse.Disk d)
                {
                    var ds = FindDisk(d.Name);
                    if (ds == null || !ds.Seen) continue;
                    var cur = new[] { d.RdSectors, d.WrSectors, d.IoMs };
                    if (ds.Prev is ulong[] p && dt > 0)
                    {
                        s.SetF(ds.R, 1, Parse.Sig(Z.SatSubU(cur[0], p[0]) * 0.5 / dt, 2));
                        s.SetF(ds.W, 1, Parse.Sig(Z.SatSubU(cur[1], p[1]) * 0.5 / dt, 2));
                        s.SetF(ds.U, 1, Math.Min(100, (double)Z.SatSubU(cur[2], p[2]) / 10 / dt));
                    }
                    ds.Prev = cur;
                }
            }
            // network
            if (ReadFd(fdNet) is string ntext)
            {
                var it = Parse.Netdev(ntext);
                while (it.Next() is Parse.Net n)
                {
                    var ns = FindNet(n.Name);
                    if (ns == null || !ns.Seen) continue;
                    if (ns.Prev is ulong[] p && dt > 0 && n.Rx >= p[0] && n.Tx >= p[1])
                    {
                        s.SetF(ns.Rx, 1, Parse.Sig((double)(n.Rx - p[0]) / 1024 / dt, 2));
                        s.SetF(ns.Tx, 1, Parse.Sig((double)(n.Tx - p[1]) / 1024 / dt, 2));
                    }
                    ns.Prev = new[] { n.Rx, n.Tx };
                    s.Set(ns.Rxt, (long)(n.Rx >> 20));
                    s.Set(ns.Txt, (long)(n.Tx >> 20));
                }
            }
            Mark(8, ref pt);
            // temperatures (millidegrees)
            // Only the CPU sensor every sample: NVMe and drive sensors issue device
            // commands (milliseconds of blocking), so they refresh every 10 s.
            bool slowTick = nowNs - lastSlowDev >= 10_000_000_000UL;
            for (int i = 0; i < ntemps; i++)
            {
                var t = temps[i];
                if (slowTick || t.Last == null || t.Name.Get() == "cpu")
                {
                    if (ReadSigned(t.Fd) is long v) t.Last = Z.DivFloor(Z.SatAdd(v, 500), 1000);
                }
                if (t.Last is long lv2) s.Set(t.Id, lv2);
            }
            bool mediumTick = nowNs - lastMedium >= MediumNs;
            if (mediumTick)
            {
                lastMedium = nowNs;
                for (int k = 0; k < nct; k++) ctLast[k] = ReadSigned(ctFds[k]) is long v ? Z.DivFloor(Z.SatAdd(v, 500), 1000) : null;
                if (nfreq > 0 || fdCpuinfo >= 0) mhzLast = ReadMhz();
            }
            if (nct > 0)
            {
                int lim = Math.Min(ncores, MaxCores);
                for (int cpu = 0; cpu < lim; cpu++)
                {
                    int slot = ctOfCpu[cpu];
                    if (slot < 0) continue;
                    if (ctLast[slot] is long v) s.Set(ctIds[cpu], v);
                }
            }
            if (mhzLast is double mhz) s.SetF(id.Mhz, 1, mhz);

            if (slowTick) Hw.RefreshStored(nowNs);
            if (boardId is uint bid && Hw.BoardMax() is double bm) s.Set(bid, (long)Z.Round(bm));
            for (int k = 0; k < nfans; k++) if (Hw.ValueAt(fanItems[k]) is double fv) s.Set(fanIds[k], (long)Z.Round(fv));
            if (battId is uint btid && Sensors.LinuxBattery(battBuf) is Sensors.Battery bat && bat.Watts is double bw) s.SetF(btid, 10, bw);
            Mark(0, ref pt);
            // RAPL
            if (Rapl_.Mode != Rapl.Mode_.None)
            {
                var w = Rapl_.Watts(nowNs);
                if (w[0] is double w0) s.SetF(id.Pkg, 10, w0);
                if (w[1] is double w1) s.SetF(id.Core, 10, w1);
                Shared.PkgW = w[0];
            }

            Mark(1, ref pt);
            // NVIDIA
            if (nv != null)
            {
                for (int i = 0; i < nv.N; i++)
                {
                    var g = nv.Read(i, slowTick);
                    var ids = nvIds[i];
                    // hold the slow fields between refreshes
                    if (slowTick)
                    {
                        nvSlow[i][0] = g.LimitW;
                        nvSlow[i][1] = g.Fan is uint f ? f : null;
                        nvSlow[i][2] = g.Pstate is int ps ? ps : null;
                    }
                    else
                    {
                        g.LimitW = nvSlow[i][0];
                        if (nvSlow[i][1] is double f) g.Fan = (uint)f;
                        if (nvSlow[i][2] is double ps) g.Pstate = (int)ps;
                    }
                    if (g.Util is uint u) s.Set(ids[0], u);
                    if (g.MemUtil is uint mu) s.Set(ids[1], mu);
                    if (g.MemUsed is ulong mused) s.Set(ids[2], (long)(mused >> 20));
                    if (g.MemTotal is ulong mt) s.Set(ids[3], (long)(mt >> 20));
                    var pw = g.PowerW;
                    if (pw is double pwv) s.SetF(ids[4], 10, pwv);
                    Shared.GpuW[i] = pw;
                    if (g.LimitW is double lw) s.SetF(ids[5], 1, lw);
                    if (g.Temp is uint tv) s.Set(ids[6], tv);
                    if (g.SmMhz is uint sm) s.Set(ids[7], sm);
                    if (g.MemMhz is uint mm) s.Set(ids[8], mm);
                    if (g.Reasons is ulong rs) s.Set(ids[9], (long)(rs & 0x7fffffff));
                    if (g.Fan is uint fan) s.Set(ids[10], fan);
                    if (g.Pstate is int pst) s.Set(ids[11], pst);
                }
            }

            Mark(2, ref pt);
            // AMD
            for (int i = 0; i < namd; i++)
            {
                var a = amd[i];
                if (ReadNum(a.Busy) is ulong bv) s.Set(a.Ids[0], ToI64(bv));
                if (ReadNum(a.Vram) is ulong vr) s.Set(a.Ids[1], (long)(vr >> 20));
                s.Set(a.Ids[2], (long)(a.VramTotal >> 20));
                if (ReadNum(a.Gtt) is ulong gt) s.Set(a.Ids[3], (long)(gt >> 20));
                s.Set(a.Ids[4], (long)(a.GttTotal >> 20));
                if (ReadSigned(a.Temp) is long tv) s.Set(a.Ids[9], Z.DivFloor(Z.SatAdd(tv, 500), 1000));
                double? pw = null;
                if (ReadNum(a.Power) is ulong pv) pw = (double)pv / 1e6;
                if (a.Apu && a.Metrics >= 0)
                {
                    int mn;
                    try { mn = Sys.PreadAll(a.Metrics, metricsBuf); }
                    catch (ZErr) { mn = 0; }
                    if (Parse.ParseGpuMetricsV2(metricsBuf.AsSpan(0, mn)) is Parse.ApuSplit sp)
                    {
                        if (sp.Socket is double sock) pw = sock;
                        s.SetF(a.Ids[6], 10, sp.Cpu);
                        if (sp.Gfx is double gfx)
                        {
                            s.SetF(a.Ids[8], 10, gfx);
                            s.SetF(a.Ids[7], 10, Math.Max(0, sp.Soc - gfx));
                        }
                        else s.SetF(a.Ids[7], 10, sp.Soc);
                    }
                }
                if (pw is double pwv) s.SetF(a.Ids[5], 10, pwv);
            }

            Mark(3, ref pt);
            if (slowTick) lastSlowDev = nowNs;
            fs.Sample(reg, s, nowNs);
            // sparse: process and agent counts
            if (nowNs - lastSlow >= SlowNs)
            {
                lastSlow = nowNs;
                ScanProcs(s);
            }
            Mark(4, ref pt);
            prevNs = nowNs;
        }

        void ScanProcs(Series.Sample s)
        {
            var ents = Sys.ListDir("/proc");
            if (ents == null) return;
            long total = 0;
            var ag = new long[3];
            foreach (var name in ents)
            {
                if (name.Length == 0 || !B.IsDigit(name[0])) continue;
                total++;
                string cp = "/proc/" + name + "/comm";
                if (cp.Length + 1 > 64) continue;
                string? comm = Sys.ReadSmall(cp, 32);
                if (comm == null) continue;
                if (AgentKind(comm) is int k) ag[k]++;
            }
            s.Set(id.Procs, total);
            for (int k = 0; k < 3; k++) s.Set(id.Ag[k], ag[k]);
        }

        /// Host description for clients (key=value lines; see docs/PROTOCOL.md).
        public override void Info(Codec.Buf output)
        {
            output.Text("os=linux\n");
            fs.Info(output);
            Line(output, "cpu=" + cpuName.Get() + "\ncores=" + ncores + "\n");
            if (bootTime is long b) Line(output, "boot=" + b + "\n");
            if (nv != null)
                for (int i = 0; i < nv.N; i++) Line(output, "gpu.g" + i + "=" + nv.DevName(i) + "\n");
            for (int i = 0; i < namd; i++) Line(output, "gpu.a" + i + "=" + (amd[i].Apu ? "Radeon (integrated)" : "Radeon") + "\n");
            for (int i = 0; i < nnets; i++)
            {
                var n = nets[i];
                Line(output, "if." + n.Name.Get() + "=" + n.Kind.Get() + "\n");
                if (Sys.Ipv4Of(n.Name.Get()) is string a) Line(output, "addr." + n.Name.Get() + "=" + a + "\n");
            }
            if (Rapl_.Problem.Length > 0 && Rapl_.Mode == Rapl.Mode_.None) Line(output, "note.rapl=" + Rapl_.Problem + "\n");
            if (Rapl_.Mode == Rapl.Mode_.Helper) output.Text(Rapl_.Legacy ? "rapl=helper-legacy\n" : "rapl=helper\n");
            if (Rapl_.Mode == Rapl.Mode_.Direct) output.Text("rapl=direct\n");
            for (int k = 0; k < nfans; k++)
            {
                var it = Hw.Items[fanItems[k]];
                Line(output, "fan." + k + "=" + it.LabelStr() + "\n");
                if (it.Max is double x) Line(output, "fan." + k + ".max=" + Z.D(x, 0) + "\n");
            }
            output.Text("sensors=1\n");
            if (nvPaged > 0) Line(output, "nvml_paged_kib=" + (nvPaged / 1024) + "\n");
        }

        /// bufPrint into a 1024-byte buffer with `try`: a longer line is NoSpaceLeft.
        static void Line(Codec.Buf output, string s)
        {
            if (s.Length > 1024) throw new ZErr("NoSpaceLeft");
            output.Text(s);
        }
    }

    /// A sample value in real units, or null.
    public static double? Sval(Series.Registry reg, Series.Sample s, uint id)
    {
        if (id >= reg.Count()) return null;
        long v = s.Get(id);
        if (v == Series.MISSING) return null;
        return (double)v / reg.Get(id).Scale;
    }

    static long ToI64(ulong v) => (long)Math.Min(v, (ulong)long.MaxValue);

    /// Agent process classification from comm: 0 claude, 1 codex, 2 node.
    public static int? AgentKind(string comm)
    {
        if (comm == "claude") return 0;
        // Claude Code's native binary is named after its version (e.g. 2.1.3)
        int dots = 0;
        bool ok = comm.Length > 0;
        foreach (char ch in comm)
        {
            if (ch == '.') dots++;
            else if (!B.IsDigit(ch)) ok = false;
        }
        if (ok && dots == 2) return 0;
        if (comm == "codex") return 1;
        if (comm == "node" || B.StartsWith(comm, "node-")) return 2;
        return null;
    }

    static readonly string[] Junk = { "AMD ", "Intel(R) ", "Core(TM) ", "(R)", "(TM)", " Processor", " CPU", " with Radeon Graphics" };

    /// "AMD Ryzen 5 5600X 6-Core Processor" -> "Ryzen 5 5600X 6-Core", in at
    /// most `cap` bytes (Zig's output buffer).
    public static string CleanCpuName(string raw, int cap)
    {
        var tmp = new char[256];
        int n = 0;
        int i = 0;
        while (i < raw.Length)
        {
            bool skipped = false;
            foreach (var j in Junk)
            {
                if (raw.AsSpan(i).StartsWith(j, StringComparison.Ordinal))
                {
                    i += j.Length;
                    skipped = true;
                    break;
                }
            }
            if (skipped) continue;
            if (n < tmp.Length) tmp[n++] = raw[i];
            i++;
        }
        // keep the first four words
        if (n == tmp.Length)
        {
            // cut at tmp's end: drop a trailing partial UTF-8 sequence
            while (n > 0 && (tmp[n - 1] & 0xC0) == 0x80) n--;
            if (n > 0 && tmp[n - 1] >= 0xC0) n--;
        }
        var o = new System.Text.StringBuilder();
        int words = 0;
        foreach (var w in B.Tokenize(new string(tmp, 0, n), " "))
        {
            if (words == 4) break;
            if (o.Length > 0 && o.Length < cap) o.Append(' ');
            o.Append(Sys.Utf8Prefix(w, cap - o.Length));
            words++;
        }
        return o.ToString();
    }
}
