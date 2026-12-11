// nvml.zig: NVIDIA Management Library through dlopen("libnvidia-ml.so.1").
// No process is ever spawned. Every symbol is optional except init/count/handle.
using System;
using System.Runtime.InteropServices;

namespace Vitals;

public sealed unsafe partial class Nvml : IDisposable
{
    [StructLayout(LayoutKind.Sequential)]
    public struct Utilization { public uint Gpu; public uint Memory; }
    [StructLayout(LayoutKind.Sequential)]
    public struct Memory { public ulong Total; public ulong Free; public ulong Used; }
    /// nvmlProcessInfo_t (v2/v3 layout).
    [StructLayout(LayoutKind.Sequential)]
    public struct ProcessInfo { public uint Pid; public ulong UsedGpuMemory; public uint GpuInstanceId; public uint ComputeInstanceId; }
    [StructLayout(LayoutKind.Sequential)]
    public struct ProcessUtil { public uint Pid; public ulong Timestamp; public uint SmUtil; public uint MemUtil; public uint EncUtil; public uint DecUtil; }

    public sealed class Stats
    {
        public uint? Util;
        public uint? MemUtil;
        public ulong? MemUsed;
        public ulong? MemTotal;
        public double? PowerW;
        public double? LimitW;
        public uint? Temp;
        public uint? SmMhz;
        public uint? MemMhz;
        public ulong? Reasons;
        public uint? Fan;
        public int? Pstate;
        public ulong? EnergyMj;
    }

    public const int MaxDevs = 8;

    // the function table (Zig's F); null pointers are absent symbols
    delegate* unmanaged<int> fInit;
    delegate* unmanaged<int> fShutdown;
    delegate* unmanaged<uint*, int> fCount;
    delegate* unmanaged<uint, nint*, int> fHandle;
    delegate* unmanaged<nint, byte*, uint, int> fName;
    delegate* unmanaged<nint, Utilization*, int> fUtil;
    delegate* unmanaged<nint, Memory*, int> fMem;
    delegate* unmanaged<nint, uint*, int> fPower;
    delegate* unmanaged<nint, uint*, int> fLimit;
    delegate* unmanaged<nint, int, uint*, int> fTemp;
    delegate* unmanaged<nint, int, uint*, int> fClock;
    delegate* unmanaged<nint, ulong*, int> fReasons;
    delegate* unmanaged<nint, uint*, int> fFan;
    delegate* unmanaged<nint, int*, int> fPstate;
    delegate* unmanaged<nint, ulong*, int> fEnergy;
    delegate* unmanaged<nint, uint*, ProcessInfo*, int> fCompute;
    delegate* unmanaged<nint, uint*, ProcessInfo*, int> fGraphics;
    delegate* unmanaged<nint, ProcessUtil*, uint*, ulong, int> fPutil;

    public nint Lib;
    public nint[] Devs = new nint[MaxDevs];
    public string[] Names = new string[MaxDevs];
    public int N;
    public ulong[] LastPutilTs = new ulong[MaxDevs];

    Nvml() { }

    static void* Sym(nint lib, string name) => NativeLibrary.TryGetExport(lib, name, out nint p) ? (void*)p : null;

    /// Load NVML and list its devices. Without a usable device (the library
    /// is installed but there is no NVIDIA GPU, or init fails) NVML is shut
    /// down and unloaded again: its init leaves ~18 MiB resident.
    public static Nvml? Load()
    {
        // no NVIDIA kernel driver: nvmlInit would fail, and it loads libcuda
        // first, which stays mapped after dlclose
        if (!DriverLoaded("/proc/driver/nvidia/version")) return null;
        if (!NativeLibrary.TryLoad("libnvidia-ml.so.1", out nint lib)) return null;
        var self = new Nvml { Lib = lib };
        bool inited = false;
        try
        {
            self.LoadFrom(ref inited);
            return self;
        }
        catch (ZErr)
        {
            if (inited && self.fShutdown != null) _ = self.fShutdown();
            NativeLibrary.Free(lib);
            return null;
        }
    }

    void LoadFrom(ref bool inited)
    {
        nint lib = Lib;
        fInit = (delegate* unmanaged<int>)Sym(lib, "nvmlInit_v2");
        fCount = (delegate* unmanaged<uint*, int>)Sym(lib, "nvmlDeviceGetCount_v2");
        fHandle = (delegate* unmanaged<uint, nint*, int>)Sym(lib, "nvmlDeviceGetHandleByIndex_v2");
        if (fInit == null || fCount == null || fHandle == null) throw new ZErr("NoNvml");
        fShutdown = (delegate* unmanaged<int>)Sym(lib, "nvmlShutdown");
        fName = (delegate* unmanaged<nint, byte*, uint, int>)Sym(lib, "nvmlDeviceGetName");
        fUtil = (delegate* unmanaged<nint, Utilization*, int>)Sym(lib, "nvmlDeviceGetUtilizationRates");
        fMem = (delegate* unmanaged<nint, Memory*, int>)Sym(lib, "nvmlDeviceGetMemoryInfo");
        fPower = (delegate* unmanaged<nint, uint*, int>)Sym(lib, "nvmlDeviceGetPowerUsage");
        fLimit = (delegate* unmanaged<nint, uint*, int>)Sym(lib, "nvmlDeviceGetEnforcedPowerLimit");
        fTemp = (delegate* unmanaged<nint, int, uint*, int>)Sym(lib, "nvmlDeviceGetTemperature");
        fClock = (delegate* unmanaged<nint, int, uint*, int>)Sym(lib, "nvmlDeviceGetClockInfo");
        fReasons = (delegate* unmanaged<nint, ulong*, int>)Sym(lib, "nvmlDeviceGetCurrentClocksEventReasons");
        if (fReasons == null) fReasons = (delegate* unmanaged<nint, ulong*, int>)Sym(lib, "nvmlDeviceGetCurrentClocksThrottleReasons");
        fFan = (delegate* unmanaged<nint, uint*, int>)Sym(lib, "nvmlDeviceGetFanSpeed");
        fPstate = (delegate* unmanaged<nint, int*, int>)Sym(lib, "nvmlDeviceGetPerformanceState");
        fEnergy = (delegate* unmanaged<nint, ulong*, int>)Sym(lib, "nvmlDeviceGetTotalEnergyConsumption");
        fCompute = (delegate* unmanaged<nint, uint*, ProcessInfo*, int>)Sym(lib, "nvmlDeviceGetComputeRunningProcesses_v3");
        if (fCompute == null) fCompute = (delegate* unmanaged<nint, uint*, ProcessInfo*, int>)Sym(lib, "nvmlDeviceGetComputeRunningProcesses_v2");
        fGraphics = (delegate* unmanaged<nint, uint*, ProcessInfo*, int>)Sym(lib, "nvmlDeviceGetGraphicsRunningProcesses_v3");
        if (fGraphics == null) fGraphics = (delegate* unmanaged<nint, uint*, ProcessInfo*, int>)Sym(lib, "nvmlDeviceGetGraphicsRunningProcesses_v2");
        fPutil = (delegate* unmanaged<nint, ProcessUtil*, uint*, ulong, int>)Sym(lib, "nvmlDeviceGetProcessUtilization");
        if (fInit() != 0) throw new ZErr("NoNvml");
        inited = true;
        uint count = 0;
        if (fCount(&count) != 0) throw new ZErr("NoNvml");
        var buf = stackalloc byte[96];
        for (uint i = 0; i < count && N < MaxDevs; i++)
        {
            nint h = 0;
            if (fHandle(i, &h) != 0) continue;
            Devs[N] = h;
            new Span<byte>(buf, 96).Clear();
            string name = "NVIDIA GPU";
            if (fName != null && fName(h, buf, 96) == 0)
            {
                var sp = new ReadOnlySpan<byte>(buf, 96);
                int z = sp.IndexOf((byte)0);
                name = B.FromBytes(z < 0 ? sp : sp.Slice(0, z));
            }
            name = Strip(Strip(name, "NVIDIA "), "GeForce ");
            Names[N] = Sys.Utf8Prefix(name, 63);
            N++;
        }
        if (N == 0) throw new ZErr("NoNvml");
    }

    public void Dispose() { }

    [LibraryImport("libc", SetLastError = true)]
    private static partial int madvise(nint addr, nuint len, int advice);

    /// nvmlInit touches ~18 MiB of libnvidia-ml's .bss and never reads it
    /// again. Ask the kernel to page those anonymous mappings out
    /// (MADV_PAGEOUT, Linux 5.4+): contents are preserved in swap/zram, where
    /// zero pages cost nothing. Without swap this is a no-op.
    public static ulong PageOutInitMemory()
    {
        if (!Sys.IsLinux) return 0;
        // read the whole map: a cut table could end in the middle of the
        // NVIDIA mappings
        string maps;
        try { maps = Sys.ReadFileAlloc("/proc/self/maps", 64 << 20); }
        catch (ZErr) { return 0; }
        bool prevNv = false;
        ulong total = 0;
        foreach (var l in maps.Split('\n'))
        {
            int sp = l.IndexOf(' ');
            string range = sp < 0 ? l : l.Substring(0, sp);
            string path = MapsPath(l);
            int dash = range.IndexOf('-');
            if (dash < 0) continue;
            if (B.ParseU(range.Substring(0, dash), ulong.MaxValue, 16) is not ulong lo) continue;
            if (B.ParseU(range.Substring(dash + 1), ulong.MaxValue, 16) is not ulong hi) continue;
            if (path.Length == 0 && prevNv && hi - lo >= 1 << 20)
            {
                if (madvise((nint)lo, (nuint)(hi - lo), 21) == 0) total += hi - lo;
            }
            prevNv = B.IndexOf(path, "libnvidia-ml") >= 0 || B.IndexOf(path, "libcuda") >= 0;
        }
        return total;
    }

    static bool DriverLoaded(string path)
    {
        if (!Sys.IsLinux) return true;
        return Sys.Exists(path);
    }

    /// The path of a /proc/self/maps line: everything after the five fields
    /// (address, perms, offset, dev, inode), spaces included.
    public static string MapsPath(string line)
    {
        int i = 0;
        for (int k = 0; k < 5; k++)
        {
            while (i < line.Length && line[i] == ' ') i++;
            while (i < line.Length && line[i] != ' ') i++;
        }
        while (i < line.Length && line[i] == ' ') i++;
        return line.Substring(i);
    }

    static string Strip(string s, string prefix) => B.StartsWith(s, prefix) ? s.Substring(prefix.Length) : s;

    public string DevName(int i) => Names[i];

    /// Read device i. `slow` also reads the rarely changing, expensive fields
    /// (fan: ~0.5 ms CPU; limit, pstate); the energy counter is never read per
    /// sample because it costs ~4 ms of CPU per call on recent drivers.
    public Stats Read(int i, bool slow)
    {
        nint h = Devs[i];
        var s = new Stats();
        if (fUtil != null)
        {
            Utilization u;
            if (fUtil(h, &u) == 0)
            {
                s.Util = u.Gpu;
                s.MemUtil = u.Memory;
            }
        }
        if (fMem != null)
        {
            Memory m;
            if (fMem(h, &m) == 0)
            {
                s.MemUsed = m.Used;
                s.MemTotal = m.Total;
            }
        }
        uint x = 0;
        if (fPower != null && fPower(h, &x) == 0) s.PowerW = (double)x / 1000;
        if (slow && fLimit != null && fLimit(h, &x) == 0) s.LimitW = (double)x / 1000;
        if (fTemp != null && fTemp(h, 0, &x) == 0) s.Temp = x;
        if (fClock != null)
        {
            if (fClock(h, 1, &x) == 0) s.SmMhz = x; // NVML_CLOCK_SM
            if (fClock(h, 2, &x) == 0) s.MemMhz = x; // NVML_CLOCK_MEM
        }
        if (fReasons != null)
        {
            ulong r = 0;
            if (fReasons(h, &r) == 0) s.Reasons = r;
        }
        if (slow)
        {
            if (fFan != null && fFan(h, &x) == 0) s.Fan = x;
            if (fPstate != null)
            {
                int p = 0;
                if (fPstate(h, &p) == 0) s.Pstate = p;
            }
        }
        return s;
    }

    /// Processes using device i (compute and graphics), VRAM in bytes.
    public int Processes(int i, ProcessInfo[] output)
    {
        int n = 0;
        fixed (ProcessInfo* o = output)
        {
            for (int k = 0; k < 2; k++)
            {
                var f = k == 0 ? fCompute : fGraphics;
                if (f == null) continue;
                uint cnt = (uint)(output.Length - n);
                // trust the driver's count only up to the room it was given
                if (cnt > 0 && f(Devs[i], &cnt, o + n) == 0) n += (int)Math.Min(cnt, (uint)(output.Length - n));
            }
        }
        return n;
    }

    /// Per-process SM utilization samples since the previous call
    /// (processUtil; `_`: ProcessUtil is the sample type).
    public int ProcessUtil_(int i, ProcessUtil[] output)
    {
        if (fPutil == null) return 0;
        uint cnt = (uint)output.Length;
        int r;
        fixed (ProcessUtil* o = output) r = fPutil(Devs[i], o, &cnt, LastPutilTs[i]);
        if (r != 0) return 0;
        cnt = Math.Min(cnt, (uint)output.Length);
        ulong newest = LastPutilTs[i];
        for (int k = 0; k < cnt; k++) newest = Math.Max(newest, output[k].Timestamp);
        LastPutilTs[i] = newest;
        return (int)cnt;
    }
}
