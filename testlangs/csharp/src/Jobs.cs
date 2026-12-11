// jobs.zig: per-job tracking for agent-coord leases.
//
// Linux (cgroup v2), every 2 s: discover agent-coord job cgroups under the
// user manager (`agent-coord-<lease>-<pid>.scope` and the leases'
// `run_unit`/`unit` services), map them to lease id, label and requester from
// agent-coord's state.json (read-only), and sample cpu.stat,
// memory.current/peak, io.stat, pressure and NVML per-process VRAM/SM.
//
// macOS (no cgroups), every 2 s: read state.json when it changed, take one
// process table snapshot (sysctl KERN_PROC_ALL) and walk each lease's
// process tree from its `pid`, summing proc_pid_rusage: CPU time (own plus
// reaped children), phys_footprint, disk bytes and ri_energy_nj. Pressure and
// GPU fields are unavailable there (null in the JSON, series absent).
//
// Series go to jobs/<day>.vjs in 5-minute blocks; a summary line goes to
// jobs/<YYYY-MM>.jsonl when the job ends. See docs/FORMAT.md ("Job files").
using System;
using System.Buffers.Binary;
using System.Collections.Generic;
using System.Runtime.InteropServices;

namespace Vitals;

public static unsafe partial class Jobs
{
    const long MISSING = Codec.MISSING;

    public const uint Interval = 2;
    public const uint BlockSlots = 150; // 5 minutes per block
    const long GpuEvery = 10;
    const int MaxJobs = 64;

    public static readonly string[] SeriesNames = { "cpu", "cpu.sys", "mem", "io.r", "io.w", "psi.cpu", "psi.mem", "psi.io", "vram", "sm", "w" };
    public static readonly uint[] SeriesScales = { 100, 100, 1, 1, 1, 1, 1, 1, 1, 1, 10 };
    internal static class S
    {
        public const int Cpu = 0;
        public const int CpuSys = 1;
        public const int Mem = 2;
        public const int IoR = 3;
        public const int IoW = 4;
        public const int PsiCpu = 5;
        public const int PsiMem = 6;
        public const int PsiIo = 7;
        public const int Vram = 8;
        public const int Sm = 9;
        public const int W = 10;
    }
    internal const int NS = 11;

    /// Zig's fixed 255-byte Str: here plain byte strings, cut on set.
    internal static class Str
    {
        // NAME_MAX: a unit name always fits whole, so findJob matches it again
        // (a cut name never matched and the job was added anew every 2 s)
        public const int Cap = 255;
        public static bool Fits(string v) => v.Length <= Cap;
        /// Longer values (labels, repos) are cut on a UTF-8 boundary so the
        /// JSON stays valid.
        public static string Set(string v) => Sys.Utf8Prefix(v, Cap);
    }

    /// A lease from agent-coord's state.json. Zig copies it by value; here it
    /// is never changed after it is built, so sharing the object is the same.
    public sealed class Lease
    {
        public string Id = "";
        public long Pid = 0; // macOS: root of the job's process tree (0: none)
        public string Agent = "";
        public string Label = "";
        public string Repo = "";
        public string RunUnit = "";
        public string Unit = "";
        public double Cores = 0;
        public double Mem = 0;
        public bool GpuLock = false;
        public string Locks = "";
        public double Granted = 0;
    }

    public sealed class Job
    {
        public Lease Lease;
        public string Unit = "";
        public int DirFd = -1;
        public int[] Fds = { -1, -1, -1, -1, -1, -1, -1, -1 }; // cpu.stat memory.current memory.peak io.stat cpu/mem/io.pressure cgroup.procs
        public long Start;
        public long SeenStart = 0;
        public long LastSeen;
        // previous counters
        public Parse.CpuStat? PrevCpu = null;
        public ulong[]? PrevIo = null;
        public ulong?[] PrevPsi = new ulong?[3];
        public ulong PrevNs = 0;
        // last absolute readings (kept after the cgroup disappears)
        public Parse.CpuStat Cpu = new();
        public ulong[] Io = new ulong[2];
        public ulong[] PsiUs = new ulong[3];
        public ulong?[] PsiBase = new ulong?[3];
        public Parse.CpuStat? CpuBase = null;
        public ulong[]? IoBase = null;
        public ulong MemPeak = 0;
        public double MemSum = 0;
        public ulong MemN = 0;
        public double CoresMax = 0;
        public uint[] Hist = new uint[256]; // cores in 0.25 steps
        public ulong VramPeak = 0;
        public double SmSum = 0;
        public ulong SmN = 0;
        public double GpuActiveS = 0;
        public double ECpuJ = 0;
        public double EGpuJ = 0;
        // GPU readings of the current tick
        public ulong VramNow = 0;
        public double SmNow = 0;
        public bool SmSeen = false;
        public double CpuDeltaUs = 0;
        // current block
        public long BlockStart = 0;
        public int[][] Block = NewBlock();
        public bool BlockUsed = false;
        // last values for live view
        public long[] Last = NewLast();
        public float[] Spark = NewSpark(); // cores, last 2 minutes
        public int SparkHead = 0;
        public bool Alive = true;
        // macOS: the lease's process tree
        public Tree? Tree_ = null;
        public int TreeRoot = 0;
        public ulong TreeStart = 0; // the root's start time (µs), 0 until seen
        public ulong[] LifeBase = new ulong[2]; // tree CPU (ns) from before the grant
        // energy counter (nJ) at the previous tick (macOS, measured)
        public ulong? PrevE = null;

        public Job(Lease lease, long start, long lastSeen)
        {
            Lease = lease;
            Start = start;
            LastSeen = lastSeen;
        }

        static int[][] NewBlock()
        {
            var b = new int[NS][];
            for (int i = 0; i < NS; i++) b[i] = new int[BlockSlots];
            return b;
        }
        static long[] NewLast()
        {
            var l = new long[NS];
            Array.Fill(l, MISSING);
            return l;
        }
        static float[] NewSpark()
        {
            var s = new float[60];
            Array.Fill(s, Z.NaN32);
            return s;
        }

        public void ClearBlock(long start)
        {
            BlockStart = start;
            foreach (var col in Block) Array.Fill(col, int.MinValue);
            BlockUsed = false;
        }
    }

    // ---------------------------------------------------------------- macOS process trees

    /// One process of the system process table (macOS KERN_PROC_ALL).
    public struct ProcEntry
    {
        public int Pid;
        public int Ppid;
        public ulong StartUs;
        public ProcEntry(int pid, int ppid, ulong startUs) { Pid = pid; Ppid = ppid; StartUs = startUs; }
    }

    /// Cumulative counters of one process (proc_pid_rusage): CPU in ns (own and
    /// of its reaped children), disk bytes, energy nJ, and its footprint now.
    /// A struct: Zig copies it by value.
    public struct Usage
    {
        public ulong U;
        public ulong S;
        public ulong Cu;
        public ulong Cs;
        public ulong Rd;
        public ulong Wr;
        public ulong E;
        public ulong Mem;
        public bool HasE;
    }

    /// `reader.read(pid)` of Tree.sample: a process's counters or null.
    public interface IUsageReader
    {
        Usage? Read(int pid);
    }

    internal sealed class Member
    {
        public int Pid;
        public int Ppid;
        public ulong StartUs;
        public Usage Use;
        // CPU already counted for vanished children that the parent's reaped
        // child time has not absorbed yet
        public ulong CredU;
        public ulong CredS;
        public bool ReadOk;
        public Member(int pid, int ppid, ulong startUs) { Pid = pid; Ppid = ppid; StartUs = startUs; }
    }

    public const int MaxMembers = 4096;

    /// A lease's process tree: its members at the last tick and monotonic totals.
    ///
    /// CPU is exact for processes reaped inside the tree: a vanished member's
    /// last counted time becomes a credit of its parent that offsets the jump of
    /// the parent's child time when it reaps it. Disk bytes and energy are own
    /// counters only: a child's activity after its last sample (and all of a
    /// child that lived less than one 2 s tick) is not counted. Processes that
    /// leave the tree (reparented to launchd) stop counting.
    public sealed class Tree
    {
        internal List<Member> Members = new();
        internal List<Member> Next = new();
        public ulong U = 0;
        public ulong S = 0;
        public ulong Rd = 0;
        public ulong Wr = 0;
        public ulong E = 0;
        public ulong Mem = 0;
        public bool HasE = false;

        /// The member with `pid` in `list` (sorted by pid).
        static Member? ByPid(List<Member> list, int pid)
        {
            int lo = 0;
            int hi = list.Count;
            while (lo < hi)
            {
                int mid = (lo + hi) / 2;
                if (list[mid].Pid < pid) lo = mid + 1; else hi = mid;
            }
            return lo < list.Count && list[lo].Pid == pid ? list[lo] : null;
        }

        static Member? FindIn(List<Member> list, int pid, ulong startUs)
        {
            var m = ByPid(list, pid);
            return m != null && m.StartUs == startUs ? m : null;
        }

        /// Walk the tree of `root` in `procs` (sorted by ppid, then pid) and add
        /// what its members used since the last call. `reader.Read(pid)` gives a
        /// process's counters or null when it cannot be read. False: the root
        /// is gone (or its pid now names another process).
        public bool Sample(ReadOnlySpan<ProcEntry> procs, int root, ulong rootStartUs, IUsageReader reader)
        {
            ProcEntry? rootE = null;
            foreach (var p in procs)
            {
                if (p.Pid == root)
                {
                    rootE = p;
                    break;
                }
            }
            if (rootE is not ProcEntry re) return false;
            if (re.StartUs != rootStartUs) return false;
            Next.Clear();
            Next.Add(new Member(re.Pid, re.Ppid, re.StartUs));
            // breadth of the walk: members are appended in visit order
            for (int k = 0; k < Next.Count; k++)
            {
                int pid = Next[k].Pid;
                // children: the run of entries whose ppid is pid
                int lo = 0;
                int hi = procs.Length;
                while (lo < hi)
                {
                    int mid = (lo + hi) / 2;
                    if (procs[mid].Ppid < pid) lo = mid + 1; else hi = mid;
                }
                for (int i = lo; i < procs.Length && procs[i].Ppid == pid; i++)
                {
                    var ch = procs[i];
                    if (ch.Pid == pid || ch.Pid <= 0) continue;
                    if (Next.Count >= MaxMembers) break;
                    Next.Add(new Member(ch.Pid, ch.Ppid, ch.StartUs));
                }
            }
            Next.Sort((a, b) => a.Pid.CompareTo(b.Pid));
            foreach (var m in Next)
            {
                if (reader.Read(m.Pid) is Usage u)
                {
                    m.Use = u;
                    m.ReadOk = true;
                }
                else if (FindIn(Members, m.Pid, m.StartUs) is Member o)
                {
                    // unreadable now: keep the last counters
                    m.Use = o.Use;
                    m.Use.Mem = 0;
                }
            }
            // members that vanished: their counted CPU goes to the parent's credit
            foreach (var o in Members)
            {
                if (FindIn(Next, o.Pid, o.StartUs) != null) continue;
                if (ByPid(Next, o.Ppid) is Member p)
                {
                    p.CredU = Z.SatAddU(p.CredU, Z.SatAddU(Z.SatAddU(o.Use.U, o.Use.Cu), o.CredU));
                    p.CredS = Z.SatAddU(p.CredS, Z.SatAddU(Z.SatAddU(o.Use.S, o.Use.Cs), o.CredS));
                }
            }
            ulong mem = 0;
            bool hasE = false;
            foreach (var m in Next)
            {
                // Zig copies the old member (o.* or a fresh one); nothing below
                // changes `o`, so a reference reads the same
                var o = FindIn(Members, m.Pid, m.StartUs) ?? new Member(m.Pid, m.Ppid, m.StartUs);
                ulong dcu = Z.SatSubU(m.Use.Cu, o.Use.Cu);
                ulong cred = Z.SatAddU(o.CredU, m.CredU);
                ulong take = Math.Min(dcu, cred);
                dcu -= take;
                m.CredU = cred - take;
                U = Z.SatAddU(U, Z.SatAddU(Z.SatSubU(m.Use.U, o.Use.U), dcu));
                ulong dcs = Z.SatSubU(m.Use.Cs, o.Use.Cs);
                cred = Z.SatAddU(o.CredS, m.CredS);
                take = Math.Min(dcs, cred);
                dcs -= take;
                m.CredS = cred - take;
                S = Z.SatAddU(S, Z.SatAddU(Z.SatSubU(m.Use.S, o.Use.S), dcs));
                Rd = Z.SatAddU(Rd, Z.SatSubU(m.Use.Rd, o.Use.Rd));
                Wr = Z.SatAddU(Wr, Z.SatSubU(m.Use.Wr, o.Use.Wr));
                E = Z.SatAddU(E, Z.SatSubU(m.Use.E, o.Use.E));
                if (m.ReadOk) mem = Z.SatAddU(mem, m.Use.Mem);
                hasE = hasE || m.Use.HasE;
            }
            Mem = mem;
            HasE = hasE;
            (Members, Next) = (Next, Members);
            return true;
        }
    }

    // macOS libSystem calls (darwin.zig declares them; kept local here)
    [LibraryImport("libc", EntryPoint = "sysctl")]
    private static partial int darwin_sysctl(int* name, uint namelen, void* oldp, nuint* oldlenp, void* newp, nuint newlen);
    [LibraryImport("libc", EntryPoint = "proc_pid_rusage")]
    private static partial int darwin_proc_pid_rusage(int pid, int flavor, void* buf);
    [LibraryImport("libc", EntryPoint = "mach_timebase_info")]
    private static partial int darwin_mach_timebase_info(uint* info);

    /// The process table (macOS): one KERN_PROC_ALL snapshot, sorted by ppid.
    sealed class ProcTable
    {
        public byte[] Raw = Array.Empty<byte>();
        public List<ProcEntry> Procs = new();

        public bool Has(int pid)
        {
            foreach (var p in Procs) if (p.Pid == pid) return true;
            return false;
        }

        // struct kinfo_proc (LP64, arm64 and x86_64): 648 bytes; kp_proc.p_starttime
        // (timeval) at 0, p_pid at 40, kp_eproc.e_ppid at 560
        const int KpSize = 648;

        public bool Load()
        {
            if (!Sys.IsMacos) return false;
            Procs.Clear();
            int* mib = stackalloc int[3] { 1, 14, 0 }; // CTL_KERN, KERN_PROC, KERN_PROC_ALL
            for (int tries = 0; tries < 4; tries++)
            {
                nuint need = 0;
                if (Raw.Length < 64 * KpSize)
                {
                    if (darwin_sysctl(mib, 3, null, &need, null, 0) != 0) return false;
                    Raw = new byte[checked((int)(need + need / 4 + 16 * KpSize))];
                }
                nuint len = (nuint)Raw.Length;
                int r;
                fixed (byte* p = Raw) r = darwin_sysctl(mib, 3, p, &len, null, 0);
                if (r != 0)
                {
                    // ENOMEM: the table grew past the buffer
                    need = 0;
                    if (darwin_sysctl(mib, 3, null, &need, null, 0) != 0) return false;
                    Raw = new byte[checked((int)Math.Max(need + need / 4, (nuint)Raw.Length * 2))];
                    continue;
                }
                int n = (int)(len / KpSize);
                for (int i = 0; i < n; i++)
                {
                    var rec = Raw.AsSpan(i * KpSize, KpSize);
                    long sec = BinaryPrimitives.ReadInt64LittleEndian(rec.Slice(0, 8));
                    int usec = BinaryPrimitives.ReadInt32LittleEndian(rec.Slice(8, 4));
                    ulong start = (ulong)Math.Max(sec, 0) * 1_000_000 + (ulong)Math.Max(usec, 0);
                    Procs.Add(new ProcEntry(BinaryPrimitives.ReadInt32LittleEndian(rec.Slice(40, 4)), BinaryPrimitives.ReadInt32LittleEndian(rec.Slice(560, 4)), start));
                }
                Procs.Sort((a, b) => a.Ppid != b.Ppid ? a.Ppid.CompareTo(b.Ppid) : a.Pid.CompareTo(b.Pid));
                return true;
            }
            return false;
        }
    }

    static ulong SatMulU(ulong a, ulong b)
    {
        UInt128 r = (UInt128)a * b;
        return r > ulong.MaxValue ? ulong.MaxValue : (ulong)r;
    }

    /// proc_pid_rusage reader (macOS): v6 for energy, v4 before macOS 14.
    sealed class RusageReader : IUsageReader
    {
        public ulong TbNum = 1;
        public ulong TbDen = 1;
        public bool V6Ok = false;
        // struct rusage_info_v6: a 16-byte UUID, then 80 u64 fields
        readonly byte[] ri = new byte[16 + 80 * 8];

        public Usage? Read(int pid)
        {
            if (!Sys.IsMacos) return null;
            bool v6 = true;
            fixed (byte* p = ri)
            {
                if (darwin_proc_pid_rusage(pid, 6, p) != 0)
                {
                    v6 = false;
                    if (V6Ok || darwin_proc_pid_rusage(pid, 4, p) != 0) return null;
                }
            }
            if (v6) V6Ok = true;
            ulong F(int k) => BinaryPrimitives.ReadUInt64LittleEndian(ri.AsSpan(16 + 8 * k, 8));
            return new Usage
            {
                U = SatMulU(F(0), TbNum) / TbDen,
                S = SatMulU(F(1), TbNum) / TbDen,
                Cu = SatMulU(F(10), TbNum) / TbDen,
                Cs = SatMulU(F(11), TbNum) / TbDen,
                Rd = F(16),
                Wr = F(17),
                E = v6 ? F(40) : 0,
                Mem = F(7),
                HasE = v6,
            };
        }
    }

    /// Per-phase thread CPU time for `vitals bench-jobs`.
    public static ulong[] ProfNs = new ulong[8];
    public static readonly string[] ProfNames = { "leases", "discover", "cgroups", "nvml", "files", "other", "nv.procs", "nv.util" };
    static ulong CpuNs()
    {
        Timespec ts;
        Libc.clock_gettime(Libc.CLOCK_THREAD_CPUTIME_ID, &ts);
        return (ulong)ts.sec * 1_000_000_000UL + (ulong)ts.nsec;
    }
    static void Mark(int slot, ref ulong t)
    {
        ulong n = CpuNs();
        ProfNs[slot] += n - t;
        t = n;
    }

    /// Job tracking is off in the daemon's config.
    public const string MsgOff = "job tracking is off on this host (jobs = false in its vitals config)";
    /// The daemon predates job tracking on this OS (no `jobs` info key).
    public const string MsgOld = "this host's vitals daemon does not track agent-coord jobs (an older version)";
    /// No agent-coord state on the host: agent-coord is optional.
    public const string MsgNoAgentCoord = "agent-coord not found on this host (no state.json): no jobs to track";

    // Zig formats paths into fixed 1024-byte buffers: `fmtz` fails past 1023
    // bytes, `bufPrint` past 1024, DirIter.open past 1023.
    static bool FitsZ(string p) => p.Length <= 1023;
    static bool FitsBuf(string p) => p.Length <= 1024;
    static List<string>? DirList(string path) => FitsZ(path) ? Sys.ListDir(path) : null;

    /// A float to i64 as Zig's @intFromFloat, except that NaN and values out
    /// of range saturate instead of panicking.
    static long F2I(double v) => Sys.SatI64(v);

    public sealed class Tracker : IDisposable
    {
        readonly Config cfg;
        public List<Job> Jobs = new();
        public List<Lease> Leases = new();
        Int128 stateMtime = 0;
        ulong stateCheckedNs = 0;
        // accumulated machine energy since the last job tick
        double accBusyUs = 0;
        double accPkgJ = 0;
        bool accPkgKnown = false;
        readonly double[] accGpuJ = new double[Nvml.MaxDevs];
        long lastTick = 0;
        long lastGpuQuery = 0;
        long lastPersist = 0;
        long lastRetention = 0;
        public readonly string JobsDir;
        readonly Codec.Scratch scratch = new();
        readonly Nvml.ProcessInfo[] procsBuf = new Nvml.ProcessInfo[256];
        readonly Nvml.ProcessUtil[] putilBuf = new Nvml.ProcessUtil[256];
        bool restored = false;
        // macOS process trees
        readonly ProcTable table = new();
        readonly RusageReader reader = new();

        public Tracker(Config cfg, Collector col)
        {
            _ = col;
            _ = lastTick;
            this.cfg = cfg;
            JobsDir = cfg.DataDir + "/jobs";
            Sys.Mkdirp(JobsDir);
            if (Sys.IsMacos)
            {
                uint* tb = stackalloc uint[2] { 0, 0 };
                if (darwin_mach_timebase_info(tb) == 0 && tb[1] > 0)
                {
                    reader.TbNum = tb[0];
                    reader.TbDen = tb[1];
                }
            }
        }

        public void Dispose()
        {
            Persist(Sys.Now());
            foreach (var j in Jobs)
            {
                FlushBlock(j);
                CloseJob(j);
            }
            Jobs.Clear();
        }

        // ------------------------------------------------------------ agent-coord state

        /// Re-read the leases from state.json if it changed (rate-limited).
        void RefreshLeases(bool force)
        {
            ulong nowNs = Sys.MonoNs();
            if (!force && nowNs - stateCheckedNs < 60UL * 1_000_000_000UL) return;
            stateCheckedNs = nowNs;
            string path = cfg.AgentCoordDir + "/state.json";
            if (!FitsZ(path)) return;
            if (Sys.MtimeNs(path) is not Int128 mt) return;
            if (mt == stateMtime) return;
            byte[] data;
            try { data = Sys.ReadFileBytes(path, 64 << 20); }
            catch (ZErr) { return; }
            if (LeasesSlice(data) is not (int, int) sl) return;
            JVal parsed;
            try { parsed = Json.Parse(data, sl.Item1, sl.Item2); }
            catch (ZErr) { return; }
            if (parsed.Kind != JKind.Array) return;
            Leases.Clear();
            foreach (var x in parsed.Arr!)
            {
                if (x.Kind != JKind.Object) continue;
                var o = x.Obj!;
                var l = new Lease();
                l.Id = Str.Set(Jstr(Get(o, "id")));
                l.Agent = Str.Set(Jstr(Get(o, "agent")));
                l.Label = Str.Set(Jstr(Get(o, "label")));
                double pid = Jnum(Get(o, "pid"));
                l.Pid = pid >= 1 && pid <= int.MaxValue ? (long)pid : 0;
                l.Repo = Str.Set(Jstr(Get(o, "repo")));
                l.RunUnit = Str.Set(Jstr(Get(o, "run_unit")));
                l.Unit = Str.Set(Jstr(Get(o, "unit")));
                l.Cores = Jnum(Get(o, "cores"));
                l.Mem = Jnum(Get(o, "mem"));
                l.Granted = Jnum(Get(o, "granted"));
                if (Get(o, "locks") is JVal lk && lk.Kind == JKind.Array)
                {
                    // Zig prints the list into a 96-byte buffer
                    string lb = "";
                    foreach (var item in lk.Arr!)
                    {
                        if (item.Kind != JKind.String) continue;
                        if (item.Str == "gpu") l.GpuLock = true;
                        string sep = lb.Length > 0 ? "," : "";
                        if (lb.Length + sep.Length + item.Str.Length > 96) break;
                        lb += sep + item.Str;
                    }
                    l.Locks = Str.Set(lb);
                }
                if (l.Id.Length > 0) Leases.Add(l);
            }
            stateMtime = mt;
        }

        Lease? FindLease(string id)
        {
            foreach (var l in Leases) if (l.Id == id) return l;
            return null;
        }

        Lease? FindLeaseByUnit(string unit)
        {
            foreach (var l in Leases)
            {
                if ((l.RunUnit.Length > 0 && l.RunUnit == unit) || (l.Unit.Length > 0 && l.Unit == unit)) return l;
            }
            return null;
        }

        // ------------------------------------------------------------ discovery

        Job? FindJob(string unit)
        {
            foreach (var j in Jobs) if (j.Unit == unit) return j;
            return null;
        }

        void Discover(long now)
        {
            var slices = DirList(cfg.CgroupRoot);
            if (slices == null) return;
            foreach (var sliceName in slices)
            {
                if (!B.EndsWith(sliceName, ".slice")) continue;
                string sdir = cfg.CgroupRoot + "/" + sliceName;
                if (!FitsBuf(sdir)) continue;
                var units = DirList(sdir);
                if (units == null) continue;
                foreach (var unit in units)
                {
                    bool isScope = B.StartsWith(unit, "agent-coord-L") && B.EndsWith(unit, ".scope");
                    bool isService = B.EndsWith(unit, ".service") && unit != "agent-coord.service";
                    if (!isScope && !isService) continue;
                    if (!Str.Fits(unit)) continue;
                    if (FindJob(unit) is Job found)
                    {
                        found.LastSeen = now;
                        continue;
                    }
                    Lease? lease;
                    if (isScope)
                    {
                        string rest = unit.Substring("agent-coord-".Length);
                        int dash = rest.IndexOf('-');
                        if (dash < 0) dash = rest.Length;
                        string id = rest.Substring(0, dash);
                        lease = FindLease(id);
                        if (lease == null)
                        {
                            RefreshLeases(true);
                            lease = FindLease(id) ?? new Lease { Id = Str.Set(id) };
                        }
                    }
                    else
                    {
                        lease = FindLeaseByUnit(unit);
                        if (lease == null) continue;
                    }
                    if (Jobs.Count >= MaxJobs) return;
                    string cdir = sdir + "/" + unit;
                    if (!FitsBuf(cdir)) continue;
                    AddJob(lease, unit, cdir, now);
                }
            }
        }

        void AddJob(Lease lease, string unit, string cdir, long now)
        {
            // a restarted managed unit keeps its lease: reuse the finished entry
            foreach (var old in Jobs)
            {
                if (old.Lease.Id == lease.Id && lease.Id.Length > 0)
                {
                    CloseJob(old);
                    old.Unit = Str.Set(unit);
                    old.Alive = true;
                    old.PrevCpu = null;
                    old.PrevIo = null;
                    old.PrevPsi = new ulong?[3];
                    old.CpuBase = null;
                    old.IoBase = null;
                    old.PsiBase = new ulong?[3];
                    OpenFds(old, cdir);
                    return;
                }
            }
            var j = new Job(lease, GrantTime(lease.Granted, now), now) { SeenStart = now };
            j.Unit = Str.Set(unit);
            j.ClearBlock(now - Z.Mod(now, Interval));
            OpenFds(j, cdir);
            Jobs.Add(j);
            Restore(j);
        }

        static readonly string[] CgFiles = { "cpu.stat", "memory.current", "memory.peak", "io.stat", "cpu.pressure", "memory.pressure", "io.pressure", "cgroup.procs" };

        static void OpenFds(Job j, string cdir)
        {
            for (int i = 0; i < CgFiles.Length; i++)
            {
                string p = cdir + "/" + CgFiles[i];
                if (!FitsZ(p)) continue;
                j.Fds[i] = Sys.TryOpenRead(p);
                if (j.Fds[i] < 0) j.Fds[i] = -1;
            }
        }

        static void CloseJob(Job j)
        {
            for (int i = 0; i < j.Fds.Length; i++)
            {
                if (j.Fds[i] >= 0)
                {
                    Sys.Close(j.Fds[i]);
                    j.Fds[i] = -1;
                }
            }
        }

        // ------------------------------------------------------------ sampling

        /// Called every daemon tick (1 s); samples jobs every 2 s.
        public void Tick(long now, Collector col)
        {
            var sh = col.Shared;
            accBusyUs += sh.BusyUs;
            if (sh.PkgW is double w0)
            {
                accPkgJ += w0 * sh.DtS;
                accPkgKnown = true;
            }
            for (int i = 0; i < Nvml.MaxDevs; i++)
            {
                if (sh.GpuW[i] is double gw) accGpuJ[i] += gw * sh.DtS;
            }
            if (Z.Mod(now, Interval) != 0) return;
            if (!restored) restored = true;
            ulong pt = CpuNs();
            if (Sys.IsMacos)
            {
                accBusyUs = 0;
                accPkgJ = 0;
                accPkgKnown = false;
                Array.Fill(accGpuJ, 0);
                TickTrees(now, ref pt);
                EndTick(now, ref pt);
                return;
            }
            TickCgroups(now, col, ref pt);
        }

        /// The Linux part of Tick (cgroups), separate so tests can run it on a
        /// fake cgroup tree on any OS.
        internal void TickCgroups(long now, Collector col, ref ulong pt)
        {
            RefreshLeases(false);
            Mark(0, ref pt);
            Discover(now);
            Mark(1, ref pt);
            ulong nowNs = Sys.MonoNs();
            // per-job cgroup counters
            double totalJobCpu = 0;
            foreach (var j in Jobs)
            {
                if (!j.Alive) continue;
                SampleJob(j, nowNs);
                totalJobCpu += j.CpuDeltaUs;
            }
            Mark(2, ref pt);
            SampleGpu(col, now);
            Mark(3, ref pt);
            // energy apportioning
            double busy = Math.Max(accBusyUs, totalJobCpu);
            var smTotal = new double[Nvml.MaxDevs];
            int lockHolders = 0;
            foreach (var j in Jobs)
            {
                if (!j.Alive) continue;
                if (j.SmSeen) smTotal[0] += j.SmNow;
                if (j.Lease.GpuLock) lockHolders += 1;
            }
            double gpuJ = 0;
            foreach (double x in accGpuJ) gpuJ += x;
            foreach (var j in Jobs)
            {
                if (!j.Alive) continue;
                double ej = 0;
                if (accPkgKnown && busy > 0) ej = accPkgJ * (j.CpuDeltaUs / busy);
                double eg = 0;
                if (smTotal[0] > 0)
                {
                    eg = gpuJ * (j.SmNow / smTotal[0]);
                }
                else if (lockHolders > 0 && j.Lease.GpuLock)
                {
                    eg = gpuJ / lockHolders;
                }
                j.ECpuJ += ej;
                j.EGpuJ += eg;
                double w = (ej + eg) / Interval;
                Record(j, now, S.W, F2I(Z.Round(w * 10)));
                if (j.VramNow > 0 || j.SmSeen)
                {
                    Record(j, now, S.Vram, (long)(j.VramNow >> 20));
                    Record(j, now, S.Sm, F2I(Z.Round(j.SmNow)));
                }
            }
            accBusyUs = 0;
            accPkgJ = 0;
            accPkgKnown = false;
            Array.Fill(accGpuJ, 0);
            EndTick(now, ref pt);
        }

        /// Drop finished jobs (summary line), persist and apply retention.
        void EndTick(long now, ref ulong pt)
        {
            // finished jobs: cgroup (or process tree) gone
            int i = 0;
            while (i < Jobs.Count)
            {
                var j = Jobs[i];
                if (!j.Alive && now - j.LastSeen > 10)
                {
                    Finish(j, now);
                    // swapRemove
                    Jobs[i] = Jobs[Jobs.Count - 1];
                    Jobs.RemoveAt(Jobs.Count - 1);
                }
                else i += 1;
            }
            Mark(5, ref pt);
            if (now - lastPersist >= 60)
            {
                Persist(now);
                lastPersist = now;
            }
            if (now - lastRetention >= 86400)
            {
                Retention(now);
                lastRetention = now;
            }
            Mark(4, ref pt);
        }

        // ------------------------------------------------------------ macOS trees

        /// Leases with a pid become jobs; each job's process tree is walked in
        /// one process table snapshot.
        void TickTrees(long now, ref ulong pt)
        {
            RefreshLeases(true);
            Mark(0, ref pt);
            foreach (var j in Jobs) j.Alive = false;
            bool wantNew = false;
            foreach (var l in Leases)
            {
                if (l.Pid <= 0) continue;
                var j = JobOfLease(l.Id);
                if (j == null)
                {
                    wantNew = true;
                    continue;
                }
                if (j.TreeRoot != l.Pid) RestartTree(j, l);
                j.Alive = true;
            }
            bool any = wantNew;
            foreach (var j in Jobs) any = any || j.Alive;
            if (!any) return;
            if (!table.Load()) return;
            Mark(1, ref pt);
            // a lease becomes a job once its process is seen (a lease whose
            // process has ended is not tracked again)
            if (wantNew)
            {
                foreach (var l in Leases)
                {
                    if (l.Pid <= 0 || JobOfLease(l.Id) != null) continue;
                    if (Jobs.Count >= MaxJobs) break;
                    if (!table.Has((int)l.Pid)) continue;
                    AddTreeJob(l, now);
                }
            }
            ulong nowNs = Sys.MonoNs();
            foreach (var j in Jobs)
            {
                if (!j.Alive) continue;
                SampleTree(j, now, nowNs);
            }
            Mark(2, ref pt);
        }

        Job? JobOfLease(string id)
        {
            foreach (var j in Jobs) if (j.Lease.Id == id) return j;
            return null;
        }

        static string TreeUnit(Lease l)
        {
            if (l.RunUnit.Length > 0) return Str.Set(l.RunUnit);
            if (l.Unit.Length > 0) return Str.Set(l.Unit);
            return Str.Set("pid-" + Z.D(l.Pid));
        }

        void AddTreeJob(Lease l, long now)
        {
            var j = new Job(l, GrantTime(l.Granted, now), now) { SeenStart = now, Tree_ = new Tree(), TreeRoot = (int)l.Pid };
            j.Unit = TreeUnit(l);
            j.ClearBlock(now - Z.Mod(now, Interval));
            Jobs.Add(j);
            Restore(j);
        }

        /// The lease's pid changed (a restarted unit or pidfile): follow the new
        /// tree; the job's totals keep counting.
        static void RestartTree(Job j, Lease l)
        {
            j.TreeRoot = (int)l.Pid;
            j.TreeStart = 0;
            j.Tree_!.Members.Clear();
            j.Unit = TreeUnit(l);
        }

        void SampleTree(Job j, long now, ulong nowNs)
        {
            var tr = j.Tree_!;
            if (j.TreeStart == 0)
            {
                foreach (var p in table.Procs)
                {
                    if (p.Pid == j.TreeRoot) j.TreeStart = p.StartUs;
                }
                if (j.TreeStart == 0)
                {
                    j.Alive = false;
                    return;
                }
            }
            bool ok = tr.Sample(CollectionsMarshal.AsSpan(table.Procs), j.TreeRoot, j.TreeStart, reader);
            if (!ok)
            {
                j.Alive = false;
                return;
            }
            j.LastSeen = now;
            double dt = j.PrevNs > 0 ? (double)(nowNs - j.PrevNs) / 1e9 : 0;
            j.CpuDeltaUs = 0;
            // a root older than the grant (hold --pid of a shell): its earlier
            // CPU time is not the job's
            if (j.CpuBase == null)
            {
                double rootS = (double)j.TreeStart / 1e6;
                if (j.Lease.Granted > 0 && rootS < j.Lease.Granted - 2)
                {
                    j.LifeBase = new[] { tr.U, tr.S };
                }
            }
            ulong userUs = Z.SatSubU(tr.U, j.LifeBase[0]) / 1000;
            ulong sysUs = Z.SatSubU(tr.S, j.LifeBase[1]) / 1000;
            RecordCpu(j, now, dt, new Parse.CpuStat { UsageUs = userUs + sysUs, UserUs = userUs, SystemUs = sysUs });
            RecordMem(j, now, tr.Mem);
            RecordIo(j, now, dt, new[] { tr.Rd, tr.Wr });
            if (tr.HasE)
            {
                if (j.PrevE is ulong e0 && dt > 0)
                {
                    double ej = (double)Z.SatSubU(tr.E, e0) / 1e9;
                    j.ECpuJ += ej;
                    Record(j, now, S.W, F2I(Z.Round(ej / dt * 10)));
                }
                j.PrevE = tr.E;
            }
            j.PrevNs = nowNs;
        }

        static string? ReadFd(int fd, byte[] buf)
        {
            if (fd < 0) return null;
            try
            {
                int n = Sys.PreadAll(fd, buf);
                return B.FromBytes(buf, 0, n);
            }
            catch (ZErr) { return null; }
        }

        readonly byte[] fdBuf = new byte[4096];

        void SampleJob(Job j, ulong nowNs)
        {
            var buf = fdBuf;
            double dt = j.PrevNs > 0 ? (double)(nowNs - j.PrevNs) / 1e9 : 0;
            j.CpuDeltaUs = 0;
            long now = Sys.Now();
            string? cpuText = ReadFd(j.Fds[0], buf);
            if (cpuText == null)
            {
                j.Alive = false;
                return;
            }
            j.LastSeen = now;
            var cs = Parse.ParseCpuStat(cpuText);
            RecordCpu(j, now, dt, cs);
            if (ReadFd(j.Fds[1], buf) is string m1 && Parse.ParseU64(B.Trim(m1, " \n")) is ulong cur)
            {
                RecordMem(j, now, cur);
            }
            if (ReadFd(j.Fds[2], buf) is string m2 && Parse.ParseU64(B.Trim(m2, " \n")) is ulong pk)
            {
                j.MemPeak = Math.Max(j.MemPeak, pk);
            }
            if (ReadFd(j.Fds[3], buf) is string m3) RecordIo(j, now, dt, Parse.ParseIoStat(m3));
            for (int k = 0; k < 3; k++)
            {
                string? text = ReadFd(j.Fds[4 + k], buf);
                if (text == null) continue;
                var ps = Parse.ParsePressure(text);
                if (ps.SomeUs is not ulong v) continue;
                if (j.PsiBase[k] == null) j.PsiBase[k] = v;
                if (j.PrevPsi[k] is ulong p && dt > 0)
                {
                    Record(j, now, S.PsiCpu + k, F2I(Z.Round(Math.Min(100, (double)Z.SatSubU(v, p) / (dt * 1e4)))));
                }
                j.PrevPsi[k] = v;
                j.PsiUs[k] = v;
            }
            j.PrevNs = nowNs;
        }

        /// Cumulative CPU of a job: the cpu and cpu.sys series, peaks, sparkline.
        void RecordCpu(Job j, long now, double dt, Parse.CpuStat cs)
        {
            if (j.CpuBase == null) j.CpuBase = cs;
            if (j.PrevCpu is Parse.CpuStat p && dt > 0)
            {
                double du = (double)Z.SatSubU(cs.UsageUs, p.UsageUs);
                j.CpuDeltaUs = du;
                double cores = du / 1e6 / dt;
                Record(j, now, S.Cpu, F2I(Z.Round(cores * 100)));
                Record(j, now, S.CpuSys, F2I(Z.Round((double)Z.SatSubU(cs.SystemUs, p.SystemUs) / 1e6 / dt * 100)));
                j.CoresMax = Math.Max(j.CoresMax, cores);
                int b = (int)Math.Min(255, Z.Round(cores * 4));
                j.Hist[b] += 1;
                j.Spark[j.SparkHead] = (float)cores;
                j.SparkHead = (j.SparkHead + 1) % j.Spark.Length;
            }
            j.PrevCpu = cs;
            j.Cpu = cs;
        }

        /// Memory in use now (bytes): the mem series, average and peak.
        void RecordMem(Job j, long now, ulong cur)
        {
            Record(j, now, S.Mem, (long)(cur >> 20));
            j.MemSum += (double)cur;
            j.MemN += 1;
            j.MemPeak = Math.Max(j.MemPeak, cur);
        }

        /// Cumulative disk bytes read and written: the io.r and io.w series.
        void RecordIo(Job j, long now, double dt, ulong[] io)
        {
            if (j.IoBase == null) j.IoBase = io;
            if (j.PrevIo is ulong[] p && dt > 0)
            {
                Record(j, now, S.IoR, F2I(Parse.Sig((double)Z.SatSubU(io[0], p[0]) / 1024 / dt, 2)));
                Record(j, now, S.IoW, F2I(Parse.Sig((double)Z.SatSubU(io[1], p[1]) / 1024 / dt, 2)));
            }
            j.PrevIo = io;
            j.Io = io;
        }

        /// Map NVML per-process VRAM and SM util to jobs via /proc/PID/cgroup.
        /// NVML per-process queries cost ~1.5 ms each, so they run every 10 s and the
        /// values are held in between (also skipped when no job is running).
        void SampleGpu(Collector col, long now)
        {
            if (!Sys.IsLinux) return;
            var nv = col.Nv;
            if (nv == null) return;
            bool any = false;
            foreach (var j in Jobs) any = any || j.Alive;
            if (any && now - lastGpuQuery >= GpuEvery)
            {
                lastGpuQuery = now;
                foreach (var j in Jobs)
                {
                    j.VramNow = 0;
                    j.SmNow = 0;
                    j.SmSeen = false;
                }
                for (int d = 0; d < nv.N; d++)
                {
                    ulong pt = CpuNs();
                    int np = nv.Processes(d, procsBuf);
                    Mark(6, ref pt);
                    for (int k = 0; k < np; k++)
                    {
                        var p = procsBuf[k];
                        if (JobOfPid(p.Pid) is not int ji) continue;
                        var j = Jobs[ji];
                        if (p.UsedGpuMemory < (1UL << 50)) j.VramNow += p.UsedGpuMemory;
                    }
                    Mark(6, ref pt);
                    int nu = nv.ProcessUtil_(d, putilBuf);
                    Mark(7, ref pt);
                    // several samples per pid are possible: average them per pid
                    for (int k = 0; k < nu; k++)
                    {
                        var u = putilBuf[k];
                        bool dup = false;
                        for (int e = 0; e < k; e++) dup = dup || putilBuf[e].Pid == u.Pid;
                        if (dup) continue;
                        double sum = 0;
                        double cnt = 0;
                        for (int e = k; e < nu; e++)
                        {
                            if (putilBuf[e].Pid == u.Pid)
                            {
                                sum += putilBuf[e].SmUtil;
                                cnt += 1;
                            }
                        }
                        if (JobOfPid(u.Pid) is not int ji) continue;
                        var j = Jobs[ji];
                        j.SmNow += sum / cnt;
                        j.SmSeen = true;
                    }
                }
                foreach (var j in Jobs) j.SmNow = Math.Min(j.SmNow, 100);
            }
            foreach (var j in Jobs)
            {
                if (!j.Alive) continue;
                j.VramPeak = Math.Max(j.VramPeak, j.VramNow);
                if (j.SmSeen)
                {
                    j.SmSum += j.SmNow;
                    j.SmN += 1;
                    if (j.SmNow > 0) j.GpuActiveS += Interval;
                }
            }
        }

        int? JobOfPid(uint pid)
        {
            string? text = Sys.ReadSmall("/proc/" + Z.D(pid) + "/cgroup", 1024);
            if (text == null) return null;
            if (Parse.CgroupV2Path(text) is not string cg) return null;
            return JobOfCgroup(cg);
        }

        /// Zig matches a unit name anywhere in the cgroup path (a substring, so
        /// `a.service` also claims processes of `xa.service`); kept as Zig does.
        internal int? JobOfCgroup(string cg)
        {
            for (int i = 0; i < Jobs.Count; i++)
            {
                var j = Jobs[i];
                if (j.Alive && cg.Contains(j.Unit, StringComparison.Ordinal)) return i;
            }
            return null;
        }

        void Record(Job j, long now, int s, long v)
        {
            if (now >= j.BlockStart + (long)BlockSlots * Interval)
            {
                FlushBlock(j);
                j.ClearBlock(now - Z.Mod(now, Interval));
            }
            if (now < j.BlockStart) return;
            int slot = (int)Z.DivFloor(now - j.BlockStart, Interval);
            j.Block[s][slot] = (int)Math.Clamp(v, (long)int.MinValue + 1, int.MaxValue);
            j.BlockUsed = true;
            j.Last[s] = v;
        }

        // ------------------------------------------------------------ files

        static long DayStart(long ts) => ts - Z.Mod(ts, 86400);

        /// Append the job's current block to jobs/<day>.vjs (framed, CRC-checked).
        void FlushBlock(Job j)
        {
            if (!j.BlockUsed) return;
            var p = new Codec.Buf();
            try { EncodeBlock(p, scratch, j.Lease.Id, j.Unit, j.BlockStart, j.Block); }
            catch (ZErr) { return; }
            var frame = new Codec.Buf(p.Len + 8);
            frame.U32((uint)p.Len);
            frame.U32(Crc32.Hash(p.RO()));
            frame.Bytes(p.RO());
            string path = JobsDir + "/" + Z.D(DayStart(j.BlockStart)) + ".vjs";
            if (!AppendFile(path, frame.RO())) return;
            j.BlockUsed = false;
        }

        static bool AppendFile(string path, ReadOnlySpan<byte> data)
        {
            if (!FitsZ(path)) return false;
            int fd;
            try { fd = Sys.OpenFlags(path, Libc.O_WRONLY | Libc.O_CREAT | Libc.O_APPEND, 0x180); }
            catch (ZErr) { return false; }
            try
            {
                Sys.WriteAll(fd, data);
                Sys.Fsync(fd);
                return true;
            }
            catch (ZErr) { return false; }
            finally { Sys.Close(fd); }
        }

        void Finish(Job j, long now)
        {
            FlushBlock(j);
            CloseJob(j);
            var b = new Codec.Buf();
            SummaryJson(b, j, now);
            b.Byte((byte)'\n');
            AppendFile(JobsDir + "/" + MonthName(now) + ".jsonl", b.RO());
        }

        /// Persist live accumulators so a daemon restart keeps job energy and peaks.
        void Persist(long now)
        {
            _ = now;
            var b = new Codec.Buf();
            foreach (var j in Jobs)
            {
                if (!j.Alive) continue;
                string line = $"{j.Unit} {Z.D(j.Start)} {Z.D(j.ECpuJ, 3)} {Z.D(j.EGpuJ, 3)} {Z.D(j.CoresMax, 3)} {Z.D(j.MemPeak)} {Z.D(j.VramPeak)} {Z.D(j.SmSum, 1)} {Z.D(j.SmN)} {Z.D(j.GpuActiveS, 1)}\n";
                if (line.Length > 512) continue; // Zig's 512-byte line buffer
                b.Text(line);
            }
            try { Sys.WriteAtomic(JobsDir, "live.state", b.RO()); }
            catch (ZErr) { }
        }

        void Restore(Job j)
        {
            string path = JobsDir + "/live.state";
            if (!FitsZ(path)) return;
            string data;
            try { data = Sys.ReadFileAlloc(path, 1 << 20); }
            catch (ZErr) { return; }
            foreach (var line in data.Split('\n'))
            {
                var f = B.Tokenize(line, " ");
                if (f.Count == 0) continue;
                int k = 1;
                string Nx() => k < f.Count ? f[k++] : "0";
                if (f[0] != j.Unit) continue;
                long st = B.ParseI64(Nx()) ?? j.Start;
                if (Sys.SaneTime(st)) j.Start = st;
                j.ECpuJ = B.ParseF64(Nx()) ?? 0;
                j.EGpuJ = B.ParseF64(Nx()) ?? 0;
                j.CoresMax = B.ParseF64(Nx()) ?? 0;
                j.MemPeak = B.ParseU64(Nx()) ?? 0;
                j.VramPeak = B.ParseU64(Nx()) ?? 0;
                j.SmSum = B.ParseF64(Nx()) ?? 0;
                j.SmN = B.ParseU64(Nx()) ?? 0;
                j.GpuActiveS = B.ParseF64(Nx()) ?? 0;
                return;
            }
        }

        void Retention(long now)
        {
            var list = DirList(JobsDir);
            if (list == null) return;
            long cutoff = Z.SatSub(now, cfg.JobsRetention);
            var names = new List<string>();
            foreach (var name in list)
            {
                bool old = false;
                if (B.EndsWith(name, ".vjs"))
                {
                    if (B.ParseI64(name.Substring(0, name.Length - 4)) is not long s) continue;
                    old = Z.SatAdd(s, 86400) < cutoff;
                }
                else if (B.EndsWith(name, ".jsonl") && name.Length == 13)
                {
                    // YYYY-MM.jsonl: drop when the whole month is past the cutoff
                    if (B.ParseI32(name.Substring(0, 4)) is not int y) continue;
                    if (B.ParseI32(name.Substring(5, 2)) is not int m) continue;
                    long monthEnd = MonthStart(m == 12 ? y + 1 : y, m == 12 ? 1 : m + 1);
                    old = monthEnd < cutoff;
                }
                if (old && name.Length < 64) names.Add(name);
            }
            foreach (var name in names)
            {
                string p = JobsDir + "/" + name;
                if (!FitsZ(p)) continue;
                Sys.Unlink(p);
            }
        }

        // ------------------------------------------------------------ API

        /// JSON for the 'j' request: live jobs plus summaries ended since `since`.
        public void WriteJson(Codec.Buf output, long since)
        {
            long now = Sys.Now();
            output.Text("{\"live\":[");
            bool first = true;
            foreach (var j in Jobs)
            {
                if (!j.Alive) continue;
                if (!first) output.Byte((byte)',');
                first = false;
                LiveJson(output, j, now);
            }
            output.Text("],\"done\":[");
            if (since > 0) AppendSummaries(JobsDir, since, output);
            // agent-coord is optional: say whether its state file exists
            string p = cfg.AgentCoordDir + "/state.json";
            bool found = FitsZ(p) && Sys.MtimeNs(p) != null;
            output.Text(found ? "],\"agent_coord\":true}" : "],\"agent_coord\":false}");
        }

        /// Series of one job (by lease id or unit) as a query result.
        public Store.Result Series(string key)
        {
            Job? live = null;
            foreach (var j in Jobs)
            {
                if (j.Lease.Id == key || j.Unit == key) live = j;
            }
            var res = ReadJobSeries(JobsDir, key, live != null ? live.Start : 0);
            if (live != null && live.BlockUsed)
            {
                var v64 = new long[BlockSlots];
                for (int s = 0; s < NS; s++)
                {
                    var col = live.Block[s];
                    for (int i = 0; i < col.Length; i++) v64[i] = col[i] == int.MinValue ? MISSING : col[i];
                    res.AddRawSlots(s, live.BlockStart, Interval, v64, SeriesScales[s]);
                }
            }
            return res;
        }

        // test hooks
        internal void RefreshLeasesForTest(bool force) => RefreshLeases(force);
        internal void PersistForTest(long now) => Persist(now);
        internal void RetentionForTest(long now) => Retention(now);
        internal void EndTickForTest(long now) { ulong pt = CpuNs(); EndTick(now, ref pt); }
    }

    // ---------------------------------------------------------------- encoding helpers

    internal static void EncodeBlock(Codec.Buf p, Codec.Scratch scratch, string lease, string unit, long start, int[][] block)
    {
        p.Str(lease);
        p.Str(unit);
        p.I64(start);
        p.U32(Interval);
        p.U32(BlockSlots);
        p.Varint(NS);
        var v64 = new long[BlockSlots];
        for (int s = 0; s < NS; s++)
        {
            p.Str(SeriesNames[s]);
            p.Varint(SeriesScales[s]);
            var col = block[s];
            for (int i = 0; i < col.Length; i++) v64[i] = col[i] == int.MinValue ? MISSING : col[i];
            Codec.EncodeColumn(scratch, p, v64);
        }
    }

    // Block start times accepted from .vjs files. Zig accepts any sane time
    // (±2^62), and a CRC-valid block near 2^61 then overflows the u32 step
    // (a panic); like Go, only [0, 2^40] is read.
    const long MinBlockStart = 0;
    const long MaxBlockStart = 1L << 40;

    /// Read every block of job `key` from jobs/*.vjs into a Result at 2 s steps.
    public static Store.Result ReadJobSeries(string dir, string key, long startHint)
    {
        // find time range first
        long lo = long.MaxValue;
        long hi = long.MinValue;
        var files = new List<long>();
        if (DirList(dir) is List<string> names)
        {
            foreach (var name in names)
            {
                if (!B.EndsWith(name, ".vjs")) continue;
                if (B.ParseI64(name.Substring(0, name.Length - 4)) is not long d) continue;
                if (!Sys.SaneTime(d)) continue;
                if (startHint > 0 && d + 86400 < startHint) continue;
                files.Add(d);
            }
        }
        files.Sort();
        var blocks = new List<byte[]>(); // payload copies matching key
        foreach (long d in files)
        {
            string path = dir + "/" + Z.D(d) + ".vjs";
            if (!FitsZ(path)) throw new ZErr("NameTooLong");
            byte[] data;
            try { data = Sys.ReadFileBytes(path, 1 << 30); }
            catch (ZErr) { continue; }
            var it = new FrameIter(data);
            while (it.Next() is ArraySegment<byte> payload)
            {
                var r = new Codec.Reader(payload.Array!, payload.Offset, payload.Count);
                string lease, unit;
                long st;
                try
                {
                    lease = r.Str();
                    unit = r.Str();
                    if (lease != key && unit != key) continue;
                    st = r.I64();
                }
                catch (ZErr) { continue; }
                // a CRC-valid block with an absurd start would overflow below
                if (st < MinBlockStart || st > MaxBlockStart) continue;
                lo = Math.Min(lo, st);
                hi = Math.Max(hi, st + BlockSlots * Interval);
                blocks.Add(payload.ToArray());
            }
        }
        // the hint (a live job's start) widens the range like a block start;
        // outside the same bounds it would overflow the step too
        if (startHint > 0 && Sys.SaneTime(startHint) && startHint <= MaxBlockStart)
        {
            lo = Math.Min(lo, startHint - Z.Mod(startHint, Interval));
            hi = Math.Max(hi, Sys.Now() + Interval);
        }
        if (lo > hi)
        {
            lo = 0;
            hi = Interval;
        }
        // keep at most ~4000 buckets
        long span = hi - lo;
        uint step = (uint)Math.Max(Interval, Z.DivFloor(span + 3999, 4000));
        uint alignedStep = step + (Interval - step % Interval) % Interval;
        var res = Store.NewResult(SeriesNames, lo, hi, alignedStep, "job");
        for (int i = 0; i < res.Series.Length; i++) res.Series[i].Scale = SeriesScales[i];
        ulong[] u = new ulong[64];
        var col = new long[BlockSlots];
        foreach (var payload in blocks)
        {
            var r = new Codec.Reader(payload);
            long st;
            uint iv, n;
            ulong ns;
            try
            {
                r.Str();
                r.Str();
                st = r.I64();
                iv = r.U32();
                n = r.U32();
                if (n != BlockSlots || iv != Interval) continue;
                ns = r.Varint();
            }
            catch (ZErr) { continue; }
            for (ulong k = 0; k < ns; k++)
            {
                string name;
                ulong scale;
                try
                {
                    name = r.Str();
                    scale = r.Varint();
                    Codec.DecodeColumn(ref r, col, ref u);
                }
                catch (ZErr) { break; }
                if (scale == 0 || scale > uint.MaxValue) continue;
                for (int si = 0; si < SeriesNames.Length; si++)
                {
                    if (SeriesNames[si] == name) res.AddRawSlots(si, st, iv, col, (uint)scale);
                }
            }
        }
        return res;
    }

    /// Frames of a .vjs file: u32 length, u32 CRC32, payload. Stops at the
    /// first torn or corrupt frame.
    public sealed class FrameIter
    {
        public readonly byte[] Data;
        public int Pos = 0;
        public FrameIter(byte[] data) { Data = data; }
        public ArraySegment<byte>? Next()
        {
            if (Data.Length - Pos < 8) return null;
            uint len = BinaryPrimitives.ReadUInt32LittleEndian(Data.AsSpan(Pos, 4));
            uint crc = BinaryPrimitives.ReadUInt32LittleEndian(Data.AsSpan(Pos + 4, 4));
            if (len > (uint)(Data.Length - Pos - 8)) return null;
            var payload = new ArraySegment<byte>(Data, Pos + 8, (int)len);
            if (Crc32.Hash(payload) != crc) return null;
            Pos += 8 + (int)len;
            return payload;
        }
    }

    // ---------------------------------------------------------------- state.json values

    internal enum JKind { Null, Bool, Number, String, Array, Object }

    /// A parsed JSON value (std.json.Value). Numbers keep their f64 reading:
    /// jnum turns integer, float and number_string alike into the same f64.
    internal sealed class JVal
    {
        public JKind Kind;
        public bool Bool;
        public double Num;
        public string Str = "";
        public List<JVal>? Arr;
        public Dictionary<string, JVal>? Obj;
    }

    static JVal? Get(Dictionary<string, JVal> o, string k) => o.TryGetValue(k, out var v) ? v : null;

    static string Jstr(JVal? v)
    {
        if (v == null) return "";
        return v.Kind == JKind.String ? v.Str : "";
    }

    static double Jnum(JVal? v)
    {
        if (v == null) return 0;
        return v.Kind == JKind.Number ? v.Num : 0;
    }

    /// std.json.parseFromSliceLeaky(std.json.Value, ...) with default options:
    /// strict RFC 8259 grammar, strict UTF-8 in strings, no unpaired
    /// surrogates in \u escapes, and duplicate object keys are an error.
    internal static class Json
    {
        public static JVal Parse(byte[] d, int off, int len)
        {
            int i = off;
            int end = off + len;
            SkipWs(d, ref i, end);
            var v = Value(d, ref i, end);
            SkipWs(d, ref i, end);
            if (i != end) throw Syntax();
            return v;
        }

        static ZErr Syntax() => new ZErr("SyntaxError");

        static void SkipWs(byte[] d, ref int i, int end)
        {
            while (i < end && (d[i] == ' ' || d[i] == '\t' || d[i] == '\n' || d[i] == '\r')) i++;
        }

        // iterative descent is not needed: nesting in state.json is shallow,
        // but a hostile file could nest deeply, so recursion is bounded by an
        // explicit stack instead
        static JVal Value(byte[] d, ref int i, int end)
        {
            var stack = new List<(JVal c, string? key)>();
            while (true)
            {
                if (i >= end) throw Syntax();
                JVal v;
                byte ch = d[i];
                if (ch == '[' || ch == '{')
                {
                    i++;
                    SkipWs(d, ref i, end);
                    var c = ch == '[' ? new JVal { Kind = JKind.Array, Arr = new() } : new JVal { Kind = JKind.Object, Obj = new(StringComparer.Ordinal) };
                    if (i < end && d[i] == (ch == '[' ? ']' : '}'))
                    {
                        i++;
                        v = c;
                    }
                    else if (ch == '{')
                    {
                        string key = Key(d, ref i, end);
                        stack.Add((c, key));
                        continue;
                    }
                    else
                    {
                        stack.Add((c, null));
                        continue;
                    }
                }
                else v = Scalar(d, ref i, end);
                // complete value: attach to the containers above it
                while (true)
                {
                    if (stack.Count == 0) return v;
                    var (c, key) = stack[^1];
                    if (c.Kind == JKind.Array) c.Arr!.Add(v);
                    else if (!c.Obj!.TryAdd(key!, v)) throw new ZErr("DuplicateField");
                    SkipWs(d, ref i, end);
                    if (i >= end) throw Syntax();
                    byte sep = d[i++];
                    byte close = c.Kind == JKind.Array ? (byte)']' : (byte)'}';
                    if (sep == ',')
                    {
                        SkipWs(d, ref i, end);
                        if (c.Kind == JKind.Object) stack[^1] = (c, Key(d, ref i, end));
                        break;
                    }
                    if (sep != close) throw Syntax();
                    stack.RemoveAt(stack.Count - 1);
                    v = c;
                }
            }
        }

        static string Key(byte[] d, ref int i, int end)
        {
            if (i >= end || d[i] != '"') throw Syntax();
            string k = String(d, ref i, end);
            SkipWs(d, ref i, end);
            if (i >= end || d[i] != ':') throw Syntax();
            i++;
            SkipWs(d, ref i, end);
            return k;
        }

        static bool Lit(byte[] d, ref int i, int end, string w)
        {
            if (end - i < w.Length) return false;
            for (int k = 0; k < w.Length; k++) if (d[i + k] != w[k]) return false;
            i += w.Length;
            return true;
        }

        static JVal Scalar(byte[] d, ref int i, int end)
        {
            byte ch = d[i];
            if (ch == '"') return new JVal { Kind = JKind.String, Str = String(d, ref i, end) };
            if (ch == 't' && Lit(d, ref i, end, "true")) return new JVal { Kind = JKind.Bool, Bool = true };
            if (ch == 'f' && Lit(d, ref i, end, "false")) return new JVal { Kind = JKind.Bool, Bool = false };
            if (ch == 'n' && Lit(d, ref i, end, "null")) return new JVal { Kind = JKind.Null };
            if (ch == '-' || (ch >= '0' && ch <= '9')) return Number(d, ref i, end);
            throw Syntax();
        }

        static bool Digit(byte[] d, int i, int end) => i < end && d[i] >= '0' && d[i] <= '9';

        static JVal Number(byte[] d, ref int i, int end)
        {
            int s = i;
            if (d[i] == '-') i++;
            if (!Digit(d, i, end)) throw Syntax();
            if (d[i] == '0') i++;
            else while (Digit(d, i, end)) i++;
            if (i < end && d[i] == '.')
            {
                i++;
                if (!Digit(d, i, end)) throw Syntax();
                while (Digit(d, i, end)) i++;
            }
            if (i < end && (d[i] == 'e' || d[i] == 'E'))
            {
                i++;
                if (i < end && (d[i] == '+' || d[i] == '-')) i++;
                if (!Digit(d, i, end)) throw Syntax();
                while (Digit(d, i, end)) i++;
            }
            string text = B.FromBytes(d, s, i - s);
            // integer, float and number_string all read as this f64 in jnum
            return new JVal { Kind = JKind.Number, Num = B.ParseF64(text) ?? 0 };
        }

        static int Hex4(byte[] d, ref int i, int end)
        {
            if (end - i < 4) throw Syntax();
            int v = 0;
            for (int k = 0; k < 4; k++)
            {
                byte c = d[i + k];
                int h = c >= '0' && c <= '9' ? c - '0' : c >= 'a' && c <= 'f' ? c - 'a' + 10 : c >= 'A' && c <= 'F' ? c - 'A' + 10 : -1;
                if (h < 0) throw Syntax();
                v = v * 16 + h;
            }
            i += 4;
            return v;
        }

        static void PutUtf8(List<byte> o, int cp)
        {
            if (cp < 0x80) o.Add((byte)cp);
            else if (cp < 0x800)
            {
                o.Add((byte)(0xC0 | (cp >> 6)));
                o.Add((byte)(0x80 | (cp & 0x3F)));
            }
            else if (cp < 0x10000)
            {
                o.Add((byte)(0xE0 | (cp >> 12)));
                o.Add((byte)(0x80 | ((cp >> 6) & 0x3F)));
                o.Add((byte)(0x80 | (cp & 0x3F)));
            }
            else
            {
                o.Add((byte)(0xF0 | (cp >> 18)));
                o.Add((byte)(0x80 | ((cp >> 12) & 0x3F)));
                o.Add((byte)(0x80 | ((cp >> 6) & 0x3F)));
                o.Add((byte)(0x80 | (cp & 0x3F)));
            }
        }

        static string String(byte[] d, ref int i, int end)
        {
            i++; // opening quote
            var o = new List<byte>();
            while (true)
            {
                if (i >= end) throw Syntax();
                byte c = d[i];
                if (c == '"')
                {
                    i++;
                    return B.FromBytes(CollectionsMarshal.AsSpan(o));
                }
                if (c < 0x20) throw Syntax();
                if (c == '\\')
                {
                    i++;
                    if (i >= end) throw Syntax();
                    byte e = d[i++];
                    switch (e)
                    {
                        case (byte)'"': o.Add((byte)'"'); break;
                        case (byte)'\\': o.Add((byte)'\\'); break;
                        case (byte)'/': o.Add((byte)'/'); break;
                        case (byte)'b': o.Add(8); break;
                        case (byte)'f': o.Add(12); break;
                        case (byte)'n': o.Add((byte)'\n'); break;
                        case (byte)'r': o.Add((byte)'\r'); break;
                        case (byte)'t': o.Add((byte)'\t'); break;
                        case (byte)'u':
                            {
                                int cp = Hex4(d, ref i, end);
                                if (cp >= 0xDC00 && cp <= 0xDFFF) throw Syntax(); // unexpected low half
                                if (cp >= 0xD800 && cp <= 0xDBFF)
                                {
                                    if (end - i < 2 || d[i] != '\\' || d[i + 1] != 'u') throw Syntax();
                                    i += 2;
                                    int lo = Hex4(d, ref i, end);
                                    if (lo < 0xDC00 || lo > 0xDFFF) throw Syntax();
                                    cp = 0x10000 + ((cp - 0xD800) << 10) + (lo - 0xDC00);
                                }
                                PutUtf8(o, cp);
                                break;
                            }
                        default: throw Syntax();
                    }
                    continue;
                }
                if (c < 0x80)
                {
                    o.Add(c);
                    i++;
                    continue;
                }
                // strict UTF-8: no overlongs, no surrogates, nothing past U+10FFFF
                int need;
                byte lo2 = 0x80, hi2 = 0xBF;
                if (c >= 0xC2 && c <= 0xDF) need = 1;
                else if (c == 0xE0) { need = 2; lo2 = 0xA0; }
                else if (c == 0xED) { need = 2; hi2 = 0x9F; }
                else if (c >= 0xE1 && c <= 0xEF) need = 2;
                else if (c == 0xF0) { need = 3; lo2 = 0x90; }
                else if (c >= 0xF1 && c <= 0xF3) need = 3;
                else if (c == 0xF4) { need = 3; hi2 = 0x8F; }
                else throw Syntax();
                if (end - i <= need) throw Syntax();
                if (d[i + 1] < lo2 || d[i + 1] > hi2) throw Syntax();
                for (int k = 2; k <= need; k++) if (d[i + k] < 0x80 || d[i + k] > 0xBF) throw Syntax();
                for (int k = 0; k <= need; k++) o.Add(d[i + k]);
                i += need + 1;
            }
        }
    }

    /// The text of the top-level "leases": [...] array of agent-coord's
    /// state.json, as (offset, length) in `data`.
    public static (int, int)? LeasesSlice(byte[] data)
    {
        ReadOnlySpan<byte> key = "\"leases\""u8;
        int at = data.AsSpan().IndexOf(key);
        if (at < 0) return null;
        int i = at + key.Length;
        while (i < data.Length && data[i] != '[')
        {
            byte b = data[i];
            if (b != ' ' && b != ':' && b != '\n' && b != '\t' && b != '\r') return null;
            i++;
        }
        int start = i;
        long depth = 0;
        bool inStr = false;
        for (; i < data.Length; i++)
        {
            byte ch = data[i];
            if (inStr)
            {
                if (ch == '\\') i += 1;
                else if (ch == '"') inStr = false;
                continue;
            }
            switch (ch)
            {
                case (byte)'"': inStr = true; break;
                case (byte)'[':
                case (byte)'{': depth += 1; break;
                case (byte)']':
                case (byte)'}':
                    depth -= 1;
                    if (depth == 0) return (start, i + 1 - start);
                    break;
            }
        }
        return null;
    }

    /// Byte-string convenience form of LeasesSlice.
    public static string? LeasesSlice(string data)
    {
        var b = B.ToBytes(data);
        return LeasesSlice(b) is (int, int) r ? B.FromBytes(b, r.Item1, r.Item2) : null;
    }

    public static void JsonStr(Codec.Buf b, string s)
    {
        b.Byte((byte)'"');
        foreach (char c in s)
        {
            switch (c)
            {
                case '"': b.Text("\\\""); break;
                case '\\': b.Text("\\\\"); break;
                case '\n': b.Text("\\n"); break;
                case '\r': b.Text("\\r"); break;
                case '\t': b.Text("\\t"); break;
                default:
                    if (c < 0x20) b.Text("\\u" + B.PadL(B.Hex(c), 4, '0'));
                    else b.Byte((byte)c);
                    break;
            }
        }
        b.Byte((byte)'"');
    }

    /// `,"key":value` where Zig printed the value into a 128-byte buffer
    /// (a longer one became "0").
    static void Kv(Codec.Buf b, string key, string val)
    {
        b.Byte((byte)',');
        JsonStr(b, key);
        b.Byte((byte)':');
        b.Text(val.Length <= 128 ? val : "0");
    }

    static double CoresP95(Job j)
    {
        ulong n = 0;
        foreach (uint x in j.Hist) n += x;
        if (n == 0) return 0;
        ulong target = (n * 95 + 99) / 100;
        ulong acc = 0;
        for (int i = 0; i < j.Hist.Length; i++)
        {
            acc += j.Hist[i];
            if (acc >= target) return (double)i / 4;
        }
        return j.CoresMax;
    }

    static void CommonJson(Codec.Buf b, Job j, long now)
    {
        b.Text("{\"v\":1,\"lease\":");
        JsonStr(b, j.Lease.Id);
        b.Text(",\"unit\":");
        JsonStr(b, j.Unit);
        b.Text(",\"label\":");
        JsonStr(b, j.Lease.Label);
        b.Text(",\"as\":");
        JsonStr(b, j.Lease.Agent);
        b.Text(",\"repo\":");
        JsonStr(b, j.Lease.Repo);
        b.Text(",\"locks\":");
        JsonStr(b, j.Lease.Locks);
        Kv(b, "start", Z.D(j.Start));
        Kv(b, "wall", Z.D(now - j.Start));
        Kv(b, "res_cores", Z.D(j.Lease.Cores, 2));
        Kv(b, "res_mem", Z.D(j.Lease.Mem, 0));
        var bas = j.CpuBase ?? j.Cpu;
        double userS = (double)Z.SatSubU(j.Cpu.UserUs, bas.UserUs) / 1e6;
        double sysS = (double)Z.SatSubU(j.Cpu.SystemUs, bas.SystemUs) / 1e6;
        // CPU time since the cgroup was created when we saw it from the start
        double totalUser = (double)j.Cpu.UserUs / 1e6;
        double totalSys = (double)j.Cpu.SystemUs / 1e6;
        Kv(b, "cpu_user_s", Z.D(totalUser, 1));
        Kv(b, "cpu_sys_s", Z.D(totalSys, 1));
        Kv(b, "cpu_seen_s", Z.D(userS + sysS, 1));
        double wall = (double)Math.Max(now - j.Start, 1);
        // without a grant time the cgroup may predate what we saw: use observed CPU only
        double avg = j.Lease.Granted > 0 ? (totalUser + totalSys) / wall : (userS + sysS) / (double)Math.Max(now - j.SeenStart, 1);
        Kv(b, "cores_avg", Z.D(avg, 2));
        Kv(b, "cores_p95", Z.D(CoresP95(j), 2));
        Kv(b, "cores_max", Z.D(j.CoresMax, 2));
        Kv(b, "mem_peak", Z.D(j.MemPeak));
        Kv(b, "mem_avg", Z.D(j.MemN > 0 ? j.MemSum / (double)j.MemN : 0, 0));
        Kv(b, "io_r", Z.D(j.Io[0]));
        Kv(b, "io_w", Z.D(j.Io[1]));
        if (j.Tree_ != null)
        {
            // macOS process trees: no pressure, no per-process GPU
            foreach (var k in new[] { "psi_cpu_s", "psi_mem_s", "psi_io_s", "vram_peak", "sm_avg", "gpu_active_s" }) Kv(b, k, "null");
        }
        else
        {
            Kv(b, "psi_cpu_s", Z.D((double)j.PsiUs[0] / 1e6, 1));
            Kv(b, "psi_mem_s", Z.D((double)j.PsiUs[1] / 1e6, 1));
            Kv(b, "psi_io_s", Z.D((double)j.PsiUs[2] / 1e6, 1));
            Kv(b, "vram_peak", Z.D(j.VramPeak));
            Kv(b, "sm_avg", Z.D(j.SmN > 0 ? j.SmSum / (double)j.SmN : 0, 1));
            Kv(b, "gpu_active_s", Z.D(j.GpuActiveS, 0));
        }
        Kv(b, "e_cpu_wh", Z.D(j.ECpuJ / 3600, 3));
        Kv(b, "e_gpu_wh", Z.D(j.EGpuJ / 3600, 3));
        Kv(b, "e_wh", Z.D((j.ECpuJ + j.EGpuJ) / 3600, 3));
    }

    internal static void SummaryJson(Codec.Buf b, Job j, long now)
    {
        CommonJson(b, j, now);
        Kv(b, "end", Z.D(now));
        b.Byte((byte)'}');
    }

    internal static void LiveJson(Codec.Buf b, Job j, long now)
    {
        CommonJson(b, j, now);
        b.Text(",\"now\":{");
        bool first = true;
        for (int s = 0; s < NS; s++)
        {
            if (j.Last[s] == MISSING) continue;
            if (!first) b.Byte((byte)',');
            first = false;
            JsonStr(b, SeriesNames[s]);
            string v = ":" + Z.D((double)j.Last[s] / (double)SeriesScales[s]);
            b.Text(v.Length <= 64 ? v : "0"); // Zig's 64-byte buffer
        }
        b.Text("},\"spark\":[");
        for (int i = 0; i < j.Spark.Length; i++)
        {
            if (i > 0) b.Byte((byte)',');
            float x = j.Spark[(j.SparkHead + i) % j.Spark.Length];
            if (float.IsNaN(x)) b.Text("null");
            else
            {
                string v = Z.D(x, 2);
                b.Text(v.Length <= 32 ? v : "null"); // Zig's 32-byte buffer
            }
        }
        b.Text("]}");
    }

    /// Unix time of a lease's grant (a float from state.json), or `now` when it
    /// is missing or not a plausible time.
    internal static long GrantTime(double granted, long now)
    {
        if (!(granted > 0)) return now;
        long t = Sys.SatI64(granted);
        return Sys.SaneTime(t) ? t : now;
    }

    /// Latest time MonthName handles: the end of year 9999. Larger times (a
    /// client's `since`) would overflow the u16 year and loop for a long time.
    const long MaxMonthTs = 253_402_300_799;

    public static string MonthName(long ts)
    {
        var dt = DateTimeOffset.FromUnixTimeSeconds(Math.Clamp(ts, 0, MaxMonthTs)).UtcDateTime;
        return Z.D0(dt.Year, 4) + "-" + Z.D0(dt.Month, 2);
    }

    internal static long MonthStart(int y, int m)
    {
        // days from civil (Howard Hinnant)
        long yy = m <= 2 ? (long)y - 1 : y;
        long era = Z.DivFloor(yy, 400);
        long yoe = yy - era * 400;
        long mp = Z.Mod((long)m + 9, 12);
        long doy = Z.DivFloor(153 * mp + 2, 5);
        long doe = yoe * 365 + Z.DivFloor(yoe, 4) - Z.DivFloor(yoe, 100) + doy;
        return (era * 146097 + doe - 719468) * 86400;
    }

    /// Append summary objects (comma-separated) ended at or after `since`.
    public static void AppendSummaries(string dir, long since, Codec.Buf output)
    {
        var names = new List<string>();
        if (DirList(dir) is List<string> all)
        {
            foreach (var name in all)
            {
                if (name.Length != 13 || !B.EndsWith(name, ".jsonl")) continue;
                names.Add(name);
            }
        }
        // directory order depends on the filesystem: sort for stable output
        names.Sort(string.CompareOrdinal);
        string sinceMonth = MonthName(since);
        bool first = true;
        foreach (var name in names)
        {
            if (string.CompareOrdinal(name.Substring(0, 7), sinceMonth) < 0) continue;
            string path = dir + "/" + name;
            if (!FitsZ(path)) throw new ZErr("NameTooLong");
            byte[] data;
            try { data = Sys.ReadFileBytes(path, 256 << 20); }
            catch (ZErr) { continue; }
            int pos = 0;
            while (pos <= data.Length)
            {
                int nl = Array.IndexOf(data, (byte)'\n', pos);
                int lend = nl < 0 ? data.Length : nl;
                var line = data.AsSpan(pos, lend - pos);
                pos = lend + 1;
                if (line.Length < 2 || line[0] != '{' || line[^1] != '}') continue;
                int e = line.IndexOf("\"end\":"u8);
                if (e < 0) continue;
                int k = e + 6;
                while (k < line.Length && ((line[k] >= '0' && line[k] <= '9') || line[k] == '-')) k++;
                if (B.ParseI64(B.FromBytes(line.Slice(e + 6, k - e - 6))) is not long endT) continue;
                if (endT < since) continue;
                if (!first) output.Byte((byte)',');
                first = false;
                output.Bytes(line);
            }
        }
    }
}
