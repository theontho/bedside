// Windows collector, modeled on src/collect/windows.rs (Win32 and Native APIs,
// no WMI, no PDH, no administrator rights):
// - CPU per logical processor: NtQuerySystemInformation(SystemProcessorPerformanceInformation)
// - Load average (Unix exponential damping over 1/5/15 min) + procs + agents: Win.ScanProcs
// - Memory: GlobalMemoryStatusEx + K32GetPerformanceInfo + SystemPageFileInformation
// - Disks: IOCTL_DISK_PERFORMANCE on \\.\PhysicalDrive0..15
// - Network: GetIfTable2 + GetIfEntry2 (physical adapters + Tailscale)
// - CPU clock: CallNtPowerInformation(ProcessorInformation)
// - Battery: GetSystemPowerStatus
// - Filesystems: fixed drives (Fs.ListWin)
using System;
using System.Collections.Generic;
using System.Text;

namespace Vitals;

public static unsafe class CollectWindows
{
    const int MaxCores = 1024;
    const int MaxDisks = 16;
    const int MaxNets = 16;
    const ulong RescanNs = 60UL * 1_000_000_000UL;
    const ulong MediumNs = 5UL * 1_000_000_000UL;
    const ulong LoadNs = 5UL * 1_000_000_000UL;

    /// "Ethernet 2" -> "ethernet-2": series names keep [a-z0-9_.-].
    public static string NetName(string alias)
    {
        var sb = new StringBuilder(alias.Length);
        foreach (char c in alias)
        {
            if (c >= 'A' && c <= 'Z') sb.Append((char)(c + 32));
            else if ((c >= 'a' && c <= 'z') || (c >= '0' && c <= '9') || c == '_' || c == '-') sb.Append(c);
            else if (sb.Length > 0 && sb[sb.Length - 1] != '-') sb.Append('-');
        }
        string t = sb.ToString().Trim('-');
        return t.Length == 0 ? "if" : Sys.Utf8Prefix(B.FromUtf16(t), 32);
    }

    /// Exponentially damped moving averages (1, 5, 15 min) as Unix kernels keep them.
    public static void Damp(double[] load, double n, double dt)
    {
        ReadOnlySpan<double> periods = stackalloc double[] { 60.0, 300.0, 900.0 };
        for (int i = 0; i < 3; i++)
        {
            double e = Math.Exp(-dt / periods[i]);
            load[i] = load[i] * e + n * (1.0 - e);
        }
    }

    sealed class Disk
    {
        public string Name = "";
        public nint Handle;
        public uint IdR, IdW, IdU;
        public bool HavePrev;
        public ulong PrevR, PrevW, PrevIdle, PrevQuery;
    }

    sealed class Net
    {
        public ulong Luid;
        public uint Index;
        public string Name = "";
        public string Kind = "";
        public uint IdRx, IdTx, IdRxTot, IdTxTot;
        public bool HavePrev;
        public ulong PrevRx, PrevTx;
        public bool Seen;
    }

    public sealed class WinCollector : Collector
    {
        readonly Series.Registry reg;
        readonly uint idCpu, idUsr, idSys;
        readonly uint idLoad1, idLoad5, idLoad15, idRun;
        readonly uint idMtotal, idMavail, idMused, idMcache, idMfree, idMwired, idMapp;
        readonly uint idSwused, idSwtotal;
        readonly uint idProcs;
        readonly uint[] idAg;
        readonly uint idCmax, idCbusy, idMhz;
        readonly uint[]? battIds;

        readonly List<uint> coreIds = new();
        Win.SYSTEM_PROCESSOR_PERFORMANCE_INFORMATION[] prevCpu = Array.Empty<Win.SYSTEM_PROCESSOR_PERFORMANCE_INFORMATION>();
        Win.SYSTEM_PROCESSOR_PERFORMANCE_INFORMATION[] curCpu = Array.Empty<Win.SYSTEM_PROCESSOR_PERFORMANCE_INFORMATION>();
        int ncores;
        ulong prevNs;

        readonly List<Disk> disks = new();
        readonly List<Net> nets = new();
        ulong lastScan;
        ulong? lastMedium;
        double? mhzLast;
        readonly Fs fs = new();
        readonly string cpuName;
        readonly long boot;

        double[]? load;
        ulong? lastLoad;
        ulong[] procBuf = Array.Empty<ulong>();
        ulong[] pfBuf = Array.Empty<ulong>();
        readonly List<double> busy = new();

        public WinCollector(Series.Registry r)
        {
            reg = r;
            boot = Sys.Now() - (long)(Win.GetTickCount64() / 1000UL);
            idCpu = r.Add("cpu", 10);
            idUsr = r.Add("cpu.usr", 1);
            idSys = r.Add("cpu.sys", 1);
            idLoad1 = r.Add("load1", 100);
            idLoad5 = r.Add("load5", 100);
            idLoad15 = r.Add("load15", 100);
            idRun = r.Add("procs.run", 1);
            idMtotal = r.Add("mem.total", 1);
            idMavail = r.Add("mem.avail", 1);
            idMused = r.Add("mem.used", 1);
            idMcache = r.Add("mem.cache", 1);
            idMfree = r.Add("mem.free", 1);
            idMwired = r.Add("mem.wired", 1);
            idMapp = r.Add("mem.app", 1);
            idSwused = r.Add("swap.used", 1);
            idSwtotal = r.Add("swap.total", 1);
            idProcs = r.Add("procs", 1);
            idAg = new[] { r.Add("ag.claude", 1), r.Add("ag.codex", 1), r.Add("ag.node", 1) };
            idCmax = r.Add("cpu.max", 10);
            idCbusy = r.Add("cpu.nbusy", 1);
            idMhz = r.Add("cpu.mhz", 1);

            string? raw = Win.RegString(@"HARDWARE\DESCRIPTION\System\CentralProcessor\0", "ProcessorNameString");
            cpuName = string.IsNullOrEmpty(raw) ? "CPU" : CollectLinux.CleanCpuName(B.FromUtf16(raw), 128);

            Win.SYSTEM_POWER_STATUS ps = default;
            if (Win.GetSystemPowerStatus(&ps) != 0 && ps.BatteryFlag != 128 && ps.BatteryFlag != 255)
                battIds = new[] { r.Add("batt", 1), r.Add("ac", 1), r.Add("batt.min", 1) };

            ScanDisks();
            lastScan = Sys.MonoNs();
        }

        public override void Dispose()
        {
            foreach (var d in disks)
                if (d.Handle != 0 && d.Handle != Win.INVALID_HANDLE_VALUE) Win.CloseHandle(d.Handle);
            disks.Clear();
        }

        void ScanDisks()
        {
            for (int n = 0; n < MaxDisks; n++)
            {
                string name = "disk" + Z.D(n);
                bool exists = false;
                foreach (var d in disks) if (d.Name == name) { exists = true; break; }
                if (exists) continue;
                string path = @"\\.\PhysicalDrive" + n;
                nint h;
                fixed (char* wp = path)
                    h = Win.CreateFileW(wp, 0, Win.FILE_SHARE_READ | Win.FILE_SHARE_WRITE, null, Win.OPEN_EXISTING, 0, 0);
                if (h == Win.INVALID_HANDLE_VALUE) continue;
                if (!DiskPerf(h, out _))
                {
                    Win.CloseHandle(h);
                    continue;
                }
                disks.Add(new Disk
                {
                    Name = name,
                    Handle = h,
                    IdR = Fs.AddFmt(reg, 1, "d." + name + ".r"),
                    IdW = Fs.AddFmt(reg, 1, "d." + name + ".w"),
                    IdU = Fs.AddFmt(reg, 1, "d." + name + ".u"),
                });
            }
        }

        static bool DiskPerf(nint h, out Win.DISK_PERFORMANCE p)
        {
            p = default;
            uint ret = 0;
            fixed (Win.DISK_PERFORMANCE* pp = &p)
                return Win.DeviceIoControl(h, Win.IOCTL_DISK_PERFORMANCE, null, 0, pp, (uint)sizeof(Win.DISK_PERFORMANCE), &ret, null) != 0;
        }

        public override void Sample(Series.Sample s)
        {
            ulong nowNs = Sys.MonoNs();
            bool rescan = nowNs - lastScan >= RescanNs;
            if (rescan)
            {
                ScanDisks();
                lastScan = nowNs;
            }
            double dt = prevNs != 0 ? (double)(nowNs - prevNs) / 1e9 : 0.0;
            Shared.DtS = dt;
            SampleCpu(s);
            if (lastLoad == null || nowNs - lastLoad.Value >= LoadNs)
            {
                double ldt = lastLoad is ulong tl ? (double)(nowNs - tl) / 1e9 : 0.0;
                lastLoad = nowNs;
                SampleProcs(s, ldt);
            }
            if (load != null)
            {
                s.SetF(idLoad1, 100, load[0]);
                s.SetF(idLoad5, 100, load[1]);
                s.SetF(idLoad15, 100, load[2]);
            }
            SampleMem(s);
            SampleDisks(s, dt);
            SampleNets(s, dt, rescan || prevNs == 0);
            if (lastMedium == null || nowNs - lastMedium.Value >= MediumNs)
            {
                lastMedium = nowNs;
                mhzLast = CpuMhz(Math.Max(ncores, 1));
            }
            if (mhzLast is double mv) s.SetF(idMhz, 1, mv);
            SampleBattery(s);
            fs.Sample(reg, s, nowNs);
            prevNs = nowNs;
        }

        void SampleCpu(Series.Sample s)
        {
            Shared.BusyUs = 0.0;
            int n = Math.Clamp((int)Win.GetActiveProcessorCount(0xFFFF), 1, MaxCores);
            if (curCpu.Length < n) curCpu = new Win.SYSTEM_PROCESSOR_PERFORMANCE_INFORMATION[n];
            int sz = sizeof(Win.SYSTEM_PROCESSOR_PERFORMANCE_INFORMATION);
            uint ret = 0;
            int st;
            fixed (Win.SYSTEM_PROCESSOR_PERFORMANCE_INFORMATION* cp = curCpu)
                st = Win.NtQuerySystemInformation(Win.SystemProcessorPerformanceInformation, cp, (uint)(n * sz), &ret);
            if (st != 0) return;
            n = Math.Min((int)(ret / (uint)sz), n);
            while (coreIds.Count < n) coreIds.Add(Fs.AddFmt(reg, 1, "c." + Z.D(coreIds.Count)));
            if (prevCpu.Length == n)
            {
                ulong tot = 0, idle = 0, user = 0;
                busy.Clear();
                for (int i = 0; i < n; i++)
                {
                    var c = curCpu[i];
                    var p = prevCpu[i];
                    ulong di = (ulong)Math.Max(unchecked(c.IdleTime - p.IdleTime), 0L);
                    ulong dk = (ulong)Math.Max(unchecked(c.KernelTime - p.KernelTime), 0L);
                    ulong du = (ulong)Math.Max(unchecked(c.UserTime - p.UserTime), 0L);
                    ulong t = dk + du; // KernelTime includes IdleTime
                    tot += t;
                    ulong im = Math.Min(di, t);
                    idle += im;
                    user += du;
                    if (t > 0)
                    {
                        double b = 100.0 * (double)(t - im) / (double)t;
                        s.SetF(coreIds[i], 1, b);
                        busy.Add(b);
                    }
                }
                if (tot > 0)
                {
                    double b = (double)(tot - idle);
                    s.SetF(idCpu, 10, 100.0 * b / (double)tot);
                    s.SetF(idUsr, 1, 100.0 * (double)user / (double)tot);
                    s.SetF(idSys, 1, 100.0 * Math.Max(b - (double)user, 0.0) / (double)tot);
                    Shared.BusyUs = b / 10.0;
                }
                if (busy.Count > 0)
                {
                    double mx = 0;
                    long nb = 0;
                    foreach (double v in busy)
                    {
                        if (v > mx) mx = v;
                        if (v >= 50.0) nb++;
                    }
                    s.SetF(idCmax, 10, mx);
                    s.Set(idCbusy, nb);
                }
            }
            ncores = n;
            if (prevCpu.Length != n) prevCpu = new Win.SYSTEM_PROCESSOR_PERFORMANCE_INFORMATION[n];
            Array.Copy(curCpu, prevCpu, n);
        }

        void SampleProcs(Series.Sample s, double dt)
        {
            long count = 0;
            uint run = 0;
            long ag0 = 0, ag1 = 0, ag2 = 0;
            bool ok = Win.ScanProcs(ref procBuf, p =>
            {
                count++;
                run += p.Runnable;
                string lower = p.Name.ToLowerInvariant();
                if (lower.EndsWith(".exe", StringComparison.Ordinal)) lower = lower.Substring(0, lower.Length - 4);
                if (CollectLinux.AgentKind(B.FromUtf16(lower)) is int k)
                {
                    if (k == 0) ag0++;
                    else if (k == 1) ag1++;
                    else if (k == 2) ag2++;
                }
            });
            if (procBuf.Length > (4 << 20)) procBuf = Array.Empty<ulong>();
            if (!ok) return;
            s.Set(idProcs, count);
            s.Set(idRun, run);
            s.Set(idAg[0], ag0);
            s.Set(idAg[1], ag1);
            s.Set(idAg[2], ag2);
            double r = run;
            if (load == null) load = new[] { r, r, r };
            else if (dt > 0.0) Damp(load, r, dt);
        }

        static long Mib(ulong b) => (long)((b >= ulong.MaxValue - (1UL << 19) ? ulong.MaxValue : b + (1UL << 19)) >> 20);

        void SampleMem(Series.Sample s)
        {
            Win.MEMORYSTATUSEX m = default;
            m.dwLength = (uint)sizeof(Win.MEMORYSTATUSEX);
            Win.PERFORMANCE_INFORMATION pi = default;
            pi.cb = (uint)sizeof(Win.PERFORMANCE_INFORMATION);
            bool ok = Win.GlobalMemoryStatusEx(&m) != 0;
            bool okPi = Win.K32GetPerformanceInfo(&pi, pi.cb) != 0;
            if (ok)
            {
                ulong used = Z.SatSubU(m.ullTotalPhys, m.ullAvailPhys);
                s.Set(idMtotal, Mib(m.ullTotalPhys));
                s.Set(idMavail, Mib(m.ullAvailPhys));
                s.Set(idMused, Mib(used));
                if (okPi)
                {
                    ulong page = pi.PageSize;
                    ulong wired = (ulong)pi.KernelNonpaged * page;
                    ulong cache = (ulong)pi.SystemCache * page;
                    s.Set(idMwired, Mib(wired));
                    s.Set(idMcache, Mib(cache));
                    s.Set(idMfree, Mib(Z.SatSubU(m.ullAvailPhys, cache)));
                    s.Set(idMapp, Mib(Z.SatSubU(used, wired)));
                }
            }
            if (Pagefiles(out ulong swTot, out ulong swUsed))
            {
                s.Set(idSwtotal, Mib(swTot));
                s.Set(idSwused, Mib(swUsed));
            }
        }

        bool Pagefiles(out ulong total, out ulong used)
        {
            total = 0;
            used = 0;
            if (pfBuf.Length == 0) pfBuf = new ulong[512];
            uint ret = 0;
            int st;
            fixed (ulong* p = pfBuf)
                st = Win.NtQuerySystemInformation(Win.SystemPageFileInformation, p, (uint)(pfBuf.Length * 8), &ret);
            if (st != 0) return false;
            const ulong page = 4096;
            fixed (ulong* p = pfBuf)
            {
                byte* b = (byte*)p;
                int off = 0;
                while (off + 16 <= (int)ret)
                {
                    uint* f = (uint*)(b + off);
                    total += (ulong)f[1] * page;
                    used += (ulong)f[2] * page;
                    if (f[0] == 0) break;
                    off += (int)f[0];
                }
            }
            return true;
        }

        void SampleDisks(Series.Sample s, double dt)
        {
            foreach (var d in disks)
            {
                if (!DiskPerf(d.Handle, out var p)) continue;
                ulong curR = unchecked((ulong)p.BytesRead);
                ulong curW = unchecked((ulong)p.BytesWritten);
                ulong curIdle = unchecked((ulong)p.IdleTime);
                ulong curQuery = unchecked((ulong)p.QueryTime);
                if (d.HavePrev && dt > 0.0)
                {
                    s.SetF(d.IdR, 1, (double)Z.SatSubU(curR, d.PrevR) / 1024.0 / dt);
                    s.SetF(d.IdW, 1, (double)Z.SatSubU(curW, d.PrevW) / 1024.0 / dt);
                    ulong q = Z.SatSubU(curQuery, d.PrevQuery);
                    if (q > 0)
                    {
                        ulong idle = Math.Min(Z.SatSubU(curIdle, d.PrevIdle), q);
                        s.SetF(d.IdU, 1, 100.0 * (double)(q - idle) / (double)q);
                    }
                }
                d.PrevR = curR;
                d.PrevW = curW;
                d.PrevIdle = curIdle;
                d.PrevQuery = curQuery;
                d.HavePrev = true;
            }
        }

        void SampleNets(Series.Sample s, double dt, bool rescan)
        {
            if (rescan) ScanNets();
            foreach (var n in nets)
            {
                Win.MIB_IF_ROW2 row = default;
                row.InterfaceLuid = n.Luid;
                n.Seen = Win.GetIfEntry2(&row) == 0;
                if (!n.Seen)
                {
                    n.HavePrev = false;
                    continue;
                }
                if (n.HavePrev && dt > 0.0)
                {
                    s.SetF(n.IdRx, 1, (double)Z.SatSubU(row.InOctets, n.PrevRx) / 1024.0 / dt);
                    s.SetF(n.IdTx, 1, (double)Z.SatSubU(row.OutOctets, n.PrevTx) / 1024.0 / dt);
                }
                s.Set(n.IdRxTot, (long)(row.InOctets >> 20));
                s.Set(n.IdTxTot, (long)(row.OutOctets >> 20));
                n.PrevRx = row.InOctets;
                n.PrevTx = row.OutOctets;
                n.HavePrev = true;
            }
        }

        void ScanNets()
        {
            Win.MIB_IF_TABLE2* t = null;
            if (Win.GetIfTable2(&t) != 0 || t == null) return;
            try
            {
                uint count = t->NumEntries;
                Win.MIB_IF_ROW2* rows = &t->FirstRow;
                for (uint i = 0; i < count; i++)
                {
                    if (nets.Count >= MaxNets) break;
                    Win.MIB_IF_ROW2* r = rows + i;
                    bool exists = false;
                    foreach (var n in nets) if (n.Luid == r->InterfaceLuid) { exists = true; break; }
                    if (exists) continue;
                    string alias = Win.FromWide(r->Alias, 257);
                    bool hw = (r->InterfaceAndOperStatusFlags & 1) != 0;
                    bool filter = (r->InterfaceAndOperStatusFlags & 2) != 0;
                    string kind;
                    if (alias.StartsWith("tailscale", StringComparison.OrdinalIgnoreCase)) kind = "tailscale";
                    else if (!hw || filter) continue;
                    else if (r->Type == 71) kind = "wifi";
                    else if (r->Type == 6) kind = "ether";
                    else continue;
                    string name = NetName(alias);
                    bool clash = false;
                    foreach (var n in nets) if (n.Name == name) { clash = true; break; }
                    if (clash) name = name + "-" + Z.D(r->InterfaceIndex);
                    nets.Add(new Net
                    {
                        Luid = r->InterfaceLuid,
                        Index = r->InterfaceIndex,
                        Name = name,
                        Kind = kind,
                        IdRx = Fs.AddFmt(reg, 1, "n." + name + ".rx"),
                        IdTx = Fs.AddFmt(reg, 1, "n." + name + ".tx"),
                        IdRxTot = Fs.AddFmt(reg, 1, "n." + name + ".rxtot"),
                        IdTxTot = Fs.AddFmt(reg, 1, "n." + name + ".txtot"),
                    });
                }
            }
            finally { Win.FreeMibTable(t); }
        }

        static double? CpuMhz(int n)
        {
            var v = new Win.PROCESSOR_POWER_INFORMATION[n];
            uint sz = (uint)(n * sizeof(Win.PROCESSOR_POWER_INFORMATION));
            int st;
            fixed (Win.PROCESSOR_POWER_INFORMATION* vp = v)
                st = Win.CallNtPowerInformation(Win.ProcessorInformation, null, 0, vp, sz);
            if (st != 0) return null;
            double sum = 0;
            int k = 0;
            for (int i = 0; i < n; i++)
            {
                if (v[i].CurrentMhz > 0)
                {
                    sum += v[i].CurrentMhz;
                    k++;
                }
            }
            return k > 0 ? sum / k : null;
        }

        void SampleBattery(Series.Sample s)
        {
            if (battIds == null) return;
            Win.SYSTEM_POWER_STATUS ps = default;
            if (Win.GetSystemPowerStatus(&ps) == 0) return;
            if (ps.BatteryLifePercent <= 100) s.Set(battIds[0], ps.BatteryLifePercent);
            if (ps.ACLineStatus <= 1) s.Set(battIds[1], ps.ACLineStatus);
            if (ps.BatteryLifeTime != uint.MaxValue && ps.ACLineStatus == 0)
                s.Set(battIds[2], ps.BatteryLifeTime / 60u);
        }

        public override void SensorList(Codec.Buf output, Series.Sample s) { }

        public override void Info(Codec.Buf output)
        {
            output.Text("os=windows\n");
            fs.Info(output);
            output.Text($"cpu={cpuName}\ncores={Z.D(ncores)}\nboot={Z.D(boot)}\n");
            var addrs = Win.Ipv4Addrs();
            foreach (var n in nets)
            {
                if (!n.Seen) continue;
                output.Text($"if.{n.Name}={n.Kind}\n");
                string idx = Z.D(n.Index);
                foreach (var (ai, ip) in addrs)
                {
                    if (ai == idx)
                    {
                        output.Text($"addr.{n.Name}={ip}\n");
                        break;
                    }
                }
            }
        }
    }
}
