// procs.zig: per-process statistics for the process panel (live only, never
// stored).
//
// The daemon scans processes only while a client asks for them (a `p`
// request in the last 10 s); otherwise this costs nothing. A scan reads, per
// process, CPU time, memory, disk bytes and (macOS) energy; rates are deltas
// against the previous scan, over the time between the two scans. Hosts
// with many processes scan less often (see `NextPeriod`). Names, users and
// command lines are looked up only for the rows sent. See docs/PROTOCOL.md
// (`p` / `P`) for the text format.
//
// What each OS gives without root:
// - Linux: /proc/<pid>/stat for every process (CPU, RSS); /proc/<pid>/io
//   (disk) only for processes of the daemon's user; per-process network
//   needs eBPF or netlink sock_diag with root, so it is not offered; energy
//   is an estimate: CPU package power split by CPU time share ("est").
// - macOS: proc_pid_rusage for processes of the daemon's user only (others
//   are counted as unreadable): CPU time, phys_footprint, disk bytes and
//   ri_energy_nj (measured energy). Network per process comes from
//   /usr/bin/nettop, run once per refresh while a client sorts by network
//   (NetworkStatistics.framework needs the com.apple.private.network.statistics
//   entitlement that only nettop has). Zig forks; here posix_spawn starts it
//   (fork is unsafe in a multithreaded .NET process), with the same argv,
//   empty environment and /dev/null for stdin and stderr.
using System;
using System.Collections.Generic;
using System.Runtime.InteropServices;
using System.Text;

namespace Vitals;

public static unsafe partial class Procs
{
    const ulong NsPerS = 1_000_000_000;
    const ulong NsPerMs = 1_000_000;

    public enum Key : byte { Cpu = 0, Mem = 1, Disk = 2, Net = 3, Energy = 4 }
    public static readonly string[] KeyNames = { "cpu", "mem", "disk", "net", "energy" };

    public static string KeyName(Key k)
    {
        int i = (int)k;
        return i < KeyNames.Length ? KeyNames[i] : "cpu";
    }

    public static Key? KeyFromName(string s)
    {
        for (int i = 0; i < KeyNames.Length; i++) if (KeyNames[i] == s) return (Key)i;
        return null;
    }

    /// One process in a scan. Rates are null when unknown (first scan, or not
    /// readable for this process).
    public sealed class Proc
    {
        public int Pid;
        public float? Cpu; // % of one core
        public ulong? Mem; // bytes (Linux RSS, macOS phys_footprint)
        public double? Rd; // disk bytes/s
        public double? Wr;
        public double? Rx; // network bytes/s
        public double? Tx;
        public float? Watts;
        public string Name = ""; // at most 32 bytes (Zig's [32]u8)

        public string NameStr() => Name;
        public void SetName(string s) => Name = Sys.Utf8Prefix(s, 32);

        /// The value a sort key ranks by (higher first); -1 when unknown.
        public double Rank(Key k) => k switch
        {
            Key.Mem => Mem is ulong m ? (double)m : -1,
            Key.Disk => Rd == null && Wr == null ? -1 : (Rd ?? 0) + (Wr ?? 0),
            Key.Net => Rx == null && Tx == null ? -1 : (Rx ?? 0) + (Tx ?? 0),
            Key.Energy => Watts is float w ? w : -1,
            _ => Cpu is float x ? x : -1,
        };
    }

    /// Indices of the `n` highest-ranked processes for `k` (ties: lower pid).
    public static int[] TopN(IReadOnlyList<Proc> list, Key k, int n)
    {
        var idx = new int[list.Count];
        for (int i = 0; i < idx.Length; i++) idx[i] = i;
        bool Lt(int a, int b)
        {
            double ra = list[a].Rank(k), rb = list[b].Rank(k);
            if (ra != rb) return ra > rb;
            return list[a].Pid < list[b].Pid;
        }
        StableSort(idx, Lt);
        int m = Math.Min(n, idx.Length);
        if (m == idx.Length) return idx;
        var o = new int[m];
        Array.Copy(idx, o, m);
        return o;
    }

    /// A stable merge sort driven by a less-than (std.mem.sort is stable;
    /// a C# Comparison would throw on an inconsistent order).
    static void StableSort(int[] a, Func<int, int, bool> lt)
    {
        if (a.Length < 2) return;
        var tmp = new int[a.Length];
        for (int w = 1; w < a.Length; w *= 2)
        {
            for (int lo = 0; lo < a.Length; lo += 2 * w)
            {
                int mid = Math.Min(lo + w, a.Length), hi = Math.Min(lo + 2 * w, a.Length);
                int i = lo, j = mid, o = lo;
                while (i < mid && j < hi) tmp[o++] = lt(a[j], a[i]) ? a[j++] : a[i++];
                while (i < mid) tmp[o++] = a[i++];
                while (j < hi) tmp[o++] = a[j++];
            }
            Array.Copy(tmp, a, a.Length);
        }
    }

    // ------------------------------------------------------------ Linux parsers

    public struct StatFields
    {
        public string Comm;
        public byte State;
        public int Ppid;
        public ulong Ticks; // utime + stime
        public uint Threads;
        public ulong Start; // starttime, clock ticks after boot
        public ulong RssPages;
    }

    public static StatFields? ParseStat(string text) => ParseStat(B.ToBytes(text));

    /// Parse /proc/<pid>/stat in place. The command name may hold spaces and
    /// parentheses, so the fields start after the last ')'.
    public static StatFields? ParseStat(ReadOnlySpan<byte> text)
    {
        int open = text.IndexOf((byte)'(');
        if (open < 0) return null;
        int close = text.LastIndexOf((byte)')');
        if (close < 0) return null;
        if (close < open || close + 2 > text.Length) return null;
        // the first 22 fields after the name, split on spaces and newlines
        // (runs of them count as one), as (start, length) pairs
        Span<int> fs = stackalloc int[22];
        Span<int> fl = stackalloc int[22];
        int n = 0;
        int i = close + 1;
        while (n < fs.Length)
        {
            while (i < text.Length && (text[i] == ' ' || text[i] == '\n')) i++;
            if (i == text.Length) break;
            int b = i;
            while (i < text.Length && text[i] != ' ' && text[i] != '\n') i++;
            fs[n] = b;
            fl[n] = i - b;
            n++;
        }
        if (n < 22) return null;
        return new StatFields
        {
            Comm = B.FromBytes(text.Slice(open + 1, close - open - 1)),
            State = fl[0] > 0 ? text[fs[0]] : (byte)'?',
            Ppid = StatI32(text.Slice(fs[1], fl[1])),
            Ticks = Z.SatAddU(StatU64(text.Slice(fs[11], fl[11])), StatU64(text.Slice(fs[12], fl[12]))),
            Threads = (uint)Math.Min(StatU64(text.Slice(fs[17], fl[17])), uint.MaxValue),
            Start = StatU64(text.Slice(fs[19], fl[19])),
            RssPages = StatU64(text.Slice(fs[21], fl[21])),
        };
    }

    /// A decimal field of /proc/<pid>/stat; 0 when it is not a number or
    /// overflows (as parseInt(u64, s, 10) catch 0, which also takes a leading
    /// '+' and '_' separators: those rare forms go through B.ParseU64).
    static ulong StatU64(ReadOnlySpan<byte> s)
    {
        ulong v = 0;
        foreach (byte ch in s)
        {
            if (ch < '0' || ch > '9') return B.ParseU64(B.FromBytes(s)) ?? 0;
            if (v > (ulong.MaxValue - (ulong)(ch - '0')) / 10) return 0;
            v = v * 10 + (ulong)(ch - '0');
        }
        return v;
    }

    /// parseInt(i32, s, 10) catch 0 (digits in place; other forms via B.ParseI32).
    static int StatI32(ReadOnlySpan<byte> s)
    {
        long v = 0;
        if (s.Length == 0) return 0;
        foreach (byte ch in s)
        {
            if (ch < '0' || ch > '9') return B.ParseI32(B.FromBytes(s)) ?? 0;
            v = v * 10 + (ch - '0');
            if (v > int.MaxValue) return 0;
        }
        return (int)v;
    }

    static bool Starts(ReadOnlySpan<byte> s, string p)
    {
        if (s.Length < p.Length) return false;
        for (int i = 0; i < p.Length; i++) if (s[i] != p[i]) return false;
        return true;
    }

    /// Plain decimal u64 (parseInt(u64, s, 10) catch null; rare forms via B.ParseU64).
    static ulong? ParseU64(ReadOnlySpan<byte> s)
    {
        if (s.Length == 0) return null;
        ulong v = 0;
        foreach (byte ch in s)
        {
            if (ch < '0' || ch > '9') return B.ParseU64(B.FromBytes(s));
            if (v > (ulong.MaxValue - (ulong)(ch - '0')) / 10) return null;
            v = v * 10 + (ulong)(ch - '0');
        }
        return v;
    }

    public static (ulong, ulong)? ParseIo(string text) => ParseIo(B.ToBytes(text));

    /// read_bytes and write_bytes from /proc/<pid>/io (storage I/O, not cache), in place.
    public static (ulong, ulong)? ParseIo(ReadOnlySpan<byte> text)
    {
        ulong? r = null, w = null;
        int pos = 0;
        while (pos <= text.Length)
        {
            int e = text.Slice(pos).IndexOf((byte)'\n');
            var line = e < 0 ? text.Slice(pos) : text.Slice(pos, e);
            pos = e < 0 ? text.Length + 1 : pos + e + 1;
            if (Starts(line, "read_bytes:")) r = ParseU64(line.Slice(11).Trim(" \t"u8));
            if (Starts(line, "write_bytes:")) w = ParseU64(line.Slice(12).Trim(" \t"u8));
        }
        return r != null && w != null ? (r.Value, w.Value) : null;
    }

    public static uint? ParseStatusUid(string text) => ParseStatusUid(B.ToBytes(text));

    /// Real uid from /proc/<pid>/status ("Uid:\treal\teffective...").
    public static uint? ParseStatusUid(ReadOnlySpan<byte> text)
    {
        int pos = 0;
        while (pos <= text.Length)
        {
            int e = text.Slice(pos).IndexOf((byte)'\n');
            var line = e < 0 ? text.Slice(pos) : text.Slice(pos, e);
            pos = e < 0 ? text.Length + 1 : pos + e + 1;
            if (!Starts(line, "Uid:")) continue;
            var f = line.Slice(4).TrimStart(" \t"u8);
            if (f.Length == 0) return null;
            int end = f.IndexOfAny(" \t"u8);
            if (end >= 0) f = f.Slice(0, end);
            return B.ParseU32(B.FromBytes(f));
        }
        return null;
    }

    static char Clean(byte ch) => ch < 0x20 || ch == 0x7f ? ' ' : (char)ch;

    /// /proc/<pid>/cmdline (NUL-separated) as one line, tabs and controls
    /// replaced, cut to `cap` bytes (Zig's buffer).
    public static string Cmdline(ReadOnlySpan<byte> raw, int cap)
    {
        var s = raw;
        while (s.Length > 0 && s[s.Length - 1] == 0) s = s.Slice(0, s.Length - 1);
        int n = Math.Min(s.Length, cap);
        var sb = new StringBuilder(n);
        for (int i = 0; i < n; i++) sb.Append(Clean(s[i]));
        return Sys.Utf8Prefix(sb.ToString(), n);
    }

    /// macOS KERN_PROCARGS2 buffer: i32 argc, exec path, NULs, argc strings.
    /// Returns the arguments joined by spaces, cut to `cap` bytes.
    public static string ProcArgs2(ReadOnlySpan<byte> raw, int cap)
    {
        if (raw.Length < 4) return "";
        int argc = System.Buffers.Binary.BinaryPrimitives.ReadInt32LittleEndian(raw);
        int i = 4;
        while (i < raw.Length && raw[i] != 0) i++; // exec path
        while (i < raw.Length && raw[i] == 0) i++; // padding
        var sb = new StringBuilder();
        int o = 0;
        for (int k = 0; k < argc && i < raw.Length && o < cap; k++)
        {
            if (k > 0)
            {
                sb.Append(' ');
                o++;
            }
            while (i < raw.Length && raw[i] != 0 && o < cap)
            {
                sb.Append(Clean(raw[i]));
                o++;
                i++;
            }
            i++;
        }
        return Sys.Utf8Prefix(sb.ToString(), o);
    }

    /// One line of `nettop -P -L 1 -x -J bytes_in,bytes_out`: "name.pid,in,out,".
    public static (int Pid, ulong Rx, ulong Tx)? ParseNettopLine(string line)
    {
        var it = line.Split(',');
        string who = it[0];
        int dot = who.LastIndexOf('.');
        if (dot < 0) return null;
        if (B.ParseI32(who.Substring(dot + 1)) is not int pid) return null;
        if (it.Length < 2 || B.ParseU64(it[1]) is not ulong rx) return null;
        if (it.Length < 3 || B.ParseU64(it[2]) is not ulong tx) return null;
        return (pid, rx, tx);
    }

    // ------------------------------------------------------------ wire format

    /// Options for an answer.
    public sealed class Opts
    {
        public Key Key = Key.Cpu;
        public int N = 20;
        /// send command lines (the Unix socket); TCP clients get names only by default
        public bool Args = true;
    }

    /// Header fields of a `P` answer.
    public sealed class Header
    {
        public Key Sort = Key.Cpu;
        public bool[] Keys = new bool[KeyNames.Length];
        public bool EnergyEst;
        public long Procs;
        public long Unreadable;
        public double Window;
        /// seconds between the daemon's scans (0: not sent, an older daemon)
        public double Interval;

        public void Reset()
        {
            Sort = Key.Cpu;
            Keys = new bool[KeyNames.Length];
            EnergyEst = false;
            Procs = 0;
            Unreadable = 0;
            Window = 0;
            Interval = 0;
        }
    }

    public sealed class Row
    {
        public int Pid;
        public string User = "";
        public double? Cpu, Mem, Rd, Wr, Rx, Tx, Watts;
        public string Name = "";
        public string Args = "";

        public double Rank(Key k) => k switch
        {
            Key.Mem => Mem ?? -1,
            Key.Disk => Rd == null && Wr == null ? -1 : (Rd ?? 0) + (Wr ?? 0),
            Key.Net => Rx == null && Tx == null ? -1 : (Rx ?? 0) + (Tx ?? 0),
            Key.Energy => Watts ?? -1,
            _ => Cpu ?? -1,
        };
    }

    static double? OptNum(string s)
    {
        if (s.Length == 0 || s == "-") return null;
        if (B.ParseF64(s) is not double v) return null;
        return double.IsFinite(v) ? v : null;
    }

    /// usize header counts: parseInt(usize) catch 0; values past i64 (Zig
    /// takes up to 2^64-1) are held as long.MaxValue.
    static long ParseCount(string v) => B.ParseU64(v) is ulong x ? (long)Math.Min(x, (ulong)long.MaxValue) : 0;

    /// Parse a `P` payload: header lines (key=value) up to an empty line, then
    /// one tab-separated row per process. Unknown header keys and extra
    /// columns are ignored.
    public static int Parse(string text, Header hdr, Row[] rows)
    {
        hdr.Reset();
        var lines = text.Split('\n');
        int li = 0;
        while (li < lines.Length)
        {
            string line = lines[li++];
            if (line.Length == 0) break;
            int eq = line.IndexOf('=');
            if (eq < 0) continue;
            string k = line.Substring(0, eq);
            string v = line.Substring(eq + 1);
            if (k == "sort") hdr.Sort = KeyFromName(v) ?? Key.Cpu;
            else if (k == "keys")
            {
                foreach (var name in v.Split(','))
                    if (KeyFromName(name) is Key kk) hdr.Keys[(int)kk] = true;
            }
            else if (k == "energy") hdr.EnergyEst = v == "est";
            else if (k == "procs") hdr.Procs = ParseCount(v);
            else if (k == "unreadable") hdr.Unreadable = ParseCount(v);
            else if (k == "window") hdr.Window = OptNum(v) ?? 0;
            else if (k == "interval") hdr.Interval = OptNum(v) ?? 0;
        }
        int n = 0;
        while (li < lines.Length)
        {
            string line = lines[li++];
            if (n == rows.Length) break;
            if (line.Length == 0) continue;
            var f = line.Split('\t');
            int fi = 0;
            string? Next() => fi < f.Length ? f[fi++] : null;
            var r = new Row();
            if (B.ParseI32(Next()!) is not int pid) continue;
            r.Pid = pid;
            r.User = Next() ?? "";
            r.Cpu = OptNum(Next() ?? "");
            r.Mem = OptNum(Next() ?? "");
            r.Rd = OptNum(Next() ?? "");
            r.Wr = OptNum(Next() ?? "");
            r.Rx = OptNum(Next() ?? "");
            r.Tx = OptNum(Next() ?? "");
            r.Watts = OptNum(Next() ?? "");
            r.Name = Next() ?? "";
            r.Args = Next() ?? "";
            rows[n] = r;
            n++;
        }
        return n;
    }

    /// Text field with tabs and line breaks replaced (they delimit the format).
    static void Field(Codec.Buf output, string s)
    {
        foreach (char ch in s) output.Byte(ch == '\t' || ch == '\n' || ch == '\r' ? (byte)' ' : (byte)ch);
    }

    static void Num(Codec.Buf output, double? v, int prec)
    {
        if (v is not double x || !double.IsFinite(x))
        {
            output.Text("-");
            return;
        }
        string t = Z.D(x, prec);
        output.Text(t.Length <= 48 ? t : "-"); // bufPrint into 48 bytes
    }

    /// Write one row (see Parse for the column order).
    public static void WriteRow(Codec.Buf output, Proc p, string user, string args)
    {
        output.Text(Z.D(p.Pid) + "\t");
        Field(output, user);
        output.Byte((byte)'\t');
        Num(output, p.Cpu is float c ? (double)c : null, 1);
        output.Byte((byte)'\t');
        Num(output, p.Mem is ulong m ? (double)m : null, 0);
        output.Byte((byte)'\t');
        Num(output, p.Rd, 0);
        output.Byte((byte)'\t');
        Num(output, p.Wr, 0);
        output.Byte((byte)'\t');
        Num(output, p.Rx, 0);
        output.Byte((byte)'\t');
        Num(output, p.Tx, 0);
        output.Byte((byte)'\t');
        Num(output, p.Watts is float w ? (double)w : null, 3);
        output.Byte((byte)'\t');
        Field(output, p.NameStr());
        output.Byte((byte)'\t');
        Field(output, args);
        output.Byte((byte)'\n');
    }

    // ------------------------------------------------------------ users

    [LibraryImport("libc", EntryPoint = "getpwuid")] private static partial nint getpwuid(uint uid);

    /// uid -> user name, cached (getpwuid once per uid).
    public sealed class Users
    {
        readonly Dictionary<uint, string> map = new();

        public string Name(uint uid)
        {
            if (map.TryGetValue(uid, out var v)) return v;
            nint pw = getpwuid(uid);
            if (pw != 0)
            {
                byte* np = *(byte**)pw; // pw_name is the first field
                int n = 0;
                while (np[n] != 0) n++;
                v = Sys.Utf8Prefix(B.FromBytes(new ReadOnlySpan<byte>(np, n)), 23);
            }
            else v = Z.D(uid);
            map[uid] = v;
            return v;
        }
    }

    // ------------------------------------------------------------ scan period

    /// How often to scan while a client wants process data. A scan costs about
    /// the same per process (mostly the kernel generating /proc/<pid>/stat), so
    /// a host with many processes scans half as often: every 2 s up to about
    /// 1,000 processes, every 4 s above. The choice is made from the last
    /// scan's count (processes seen, unreadable ones included) with hysteresis
    /// so it does not flap: 2 s -> 4 s above `LargeAbove`, 4 s -> 2 s below
    /// `SmallBelow`. Rates are always computed over the actual time between
    /// the two scans, so they stay right at either period.
    public const ulong PeriodSmallNs = 2 * NsPerS;
    public const ulong PeriodLargeNs = 4 * NsPerS;
    public const int LargeAbove = 1100;
    public const int SmallBelow = 900;

    /// The period after a scan that saw `procs` processes, from the current one.
    public static ulong NextPeriod(ulong cur, int procs)
    {
        if (cur == PeriodLargeNs) return procs < SmallBelow ? PeriodSmallNs : PeriodLargeNs;
        return procs > LargeAbove ? PeriodLargeNs : PeriodSmallNs;
    }

    /// The mean CPU package power over a scan window, for the Linux energy
    /// split: the caller adds each sample taken since the last scan and takes
    /// the mean at the next one, so a 4 s window splits 4 s of power, not the
    /// last second's.
    public sealed class PowerMean
    {
        public double Sum;
        public uint N;

        public void Add(double? w)
        {
            if (w is not double x) return;
            if (!double.IsFinite(x)) return;
            Sum += x;
            N += 1;
        }

        /// The mean since the last take (`fallback` when nothing was added); clears.
        public double? Take(double? fallback)
        {
            double? r = N > 0 ? Sum / (double)N : fallback;
            Sum = 0;
            N = 0;
            return r;
        }
    }

    // ------------------------------------------------------------ scanner

    public sealed class Prev
    {
        public ulong Start;
        public ulong Cpu; // Linux clock ticks; macOS ns
        public ulong? Rd;
        public ulong? Wr;
        public ulong? Energy; // nJ
        public bool IoDenied;
        /// Linux: /proc/<pid>/stat and /proc/<pid>/io kept open (pread is ~2.5x
        /// cheaper than openat + read + close); owned by whichever map holds
        /// the entry
        public int StatFd = -1;
        public int IoFd = -1;

        public Prev Clone() => (Prev)MemberwiseClone();
    }

    const ulong NoDticks = ulong.MaxValue;

    [LibraryImport("libc", EntryPoint = "openat", SetLastError = true)] private static partial int openat(int dirfd, byte* path, int flags); // variadic mode omitted: never O_CREAT
    [LibraryImport("libc", EntryPoint = "waitpid", SetLastError = true)] private static partial int waitpid(int pid, int* status, int options);
    [LibraryImport("libc", EntryPoint = "posix_spawn")] private static partial int posix_spawn(int* pid, byte* path, void* actions, void* attr, byte** argv, byte** envp);
    [LibraryImport("libc", EntryPoint = "posix_spawn_file_actions_init")] private static partial int posix_spawn_file_actions_init(void* fa);
    [LibraryImport("libc", EntryPoint = "posix_spawn_file_actions_destroy")] private static partial int posix_spawn_file_actions_destroy(void* fa);
    [LibraryImport("libc", EntryPoint = "posix_spawn_file_actions_adddup2")] private static partial int posix_spawn_file_actions_adddup2(void* fa, int fd, int newfd);
    [LibraryImport("libc", EntryPoint = "posix_spawn_file_actions_addopen")] private static partial int posix_spawn_file_actions_addopen(void* fa, int fd, byte* path, int oflag, int mode);
    static readonly int RLIMIT_NOFILE = Sys.IsMacos ? 8 : 7;
    static readonly int _SC_PAGESIZE = Sys.IsMacos ? 29 : 30;

    static int OpenAt(int dirfd, string path)
    {
        fixed (byte* p = Libc.Z(path)) return openat(dirfd, p, Libc.O_RDONLY | Libc.O_CLOEXEC);
    }

    /// openat(dirfd, name + "/" + file) with the path built on the stack.
    static int OpenAt(int dirfd, string name, string file)
    {
        int len = name.Length + 1 + file.Length;
        if (len > 255) return -1;
        byte* p = stackalloc byte[len + 1];
        int k = 0;
        foreach (char c in name) p[k++] = (byte)c;
        p[k++] = (byte)'/';
        foreach (char c in file) p[k++] = (byte)c;
        p[k] = 0;
        return openat(dirfd, p, Libc.O_RDONLY | Libc.O_CLOEXEC);
    }

    /// One pread into buf: the length read, or -1 on an error.
    static int PreadOnceLen(int fd, byte[] buf)
    {
        try { return Sys.PreadOnce(fd, buf); }
        catch (ZErr) { return -1; }
    }

    public sealed class Scanner : IDisposable
    {
        public List<Proc> List = new();
        /// Linux: per list entry, CPU ticks since the previous scan of the same
        /// process (NoDticks: none), for the energy split
        public List<ulong> Dticks = new();
        public Dictionary<int, Prev> Prev_ = new();
        public Dictionary<int, Prev> Next = new();
        public ulong LastNs;
        public double WindowS;
        public int Unreadable;
        /// scan period chosen from the last scan's process count (NextPeriod)
        public ulong PeriodNs = PeriodSmallNs;
        public Users Users_ = new();
        public bool EnergyEst = Sys.IsLinux;
        // Linux
        public string Root = "/proc";
        public int ProcFd = -1;
        public ulong Page = 4096;
        /// stat files kept open, and how many may be (below RLIMIT_NOFILE)
        public int OpenFds;
        public int FdBudget;
        // macOS
        int[] pids = Array.Empty<int>();
        public ulong TbNum = 1;
        public ulong TbDen = 1;
        // network (macOS nettop), on demand
        public ulong NetUntilNs;
        public ulong NetLastNs;
        Dictionary<int, (ulong, ulong)> netPrev = new();
        readonly Dictionary<int, (double, double)> netRates = new();
        public bool NetOk;
        byte[] argsBuf = Array.Empty<byte>();
        /// proc_pid_rusage v6 works on this kernel
        public bool V6Ok;
        // Windows
        ulong[] winProcBuf = Array.Empty<ulong>();
        ulong[] winCmdBuf = Array.Empty<ulong>();

        public Scanner() : this("/proc") { }

        /// A scanner of another proc root (tests use a fake one; Linux only).
        public static Scanner InitAt(string root) => new Scanner(root);

        public Scanner(string root)
        {
            Root = root;
            if (Sys.IsLinux)
            {
                fixed (byte* p = Libc.Z(root)) ProcFd = Libc.open(p, Libc.O_RDONLY | Libc.O_DIRECTORY | Libc.O_CLOEXEC, 0);
                long ps = Libc.sysconf(_SC_PAGESIZE);
                if (ps > 0) Page = (ulong)ps;
                // room for a stat fd per process: raise the soft limit toward
                // the hard one, and leave 512 for clients and collectors
                ulong* rl = stackalloc ulong[2]; // cur, max
                if (Libc.getrlimit(RLIMIT_NOFILE, rl) == 0)
                {
                    ulong want = Math.Min(rl[1], 16384UL);
                    if (rl[0] < want)
                    {
                        rl[0] = want;
                        Libc.setrlimit(RLIMIT_NOFILE, rl);
                        Libc.getrlimit(RLIMIT_NOFILE, rl);
                    }
                    FdBudget = (int)Z.SatSubU(Math.Min(rl[0], 16384UL), 512);
                }
            }
            if (Sys.IsMacos)
            {
                Darwin.TimebaseInfo tb = default;
                if (Darwin.MachTimebaseInfo(&tb) == 0 && tb.Denom > 0)
                {
                    TbNum = tb.Numer;
                    TbDen = tb.Denom;
                }
                fixed (byte* p = Libc.Z("/usr/bin/nettop")) NetOk = Libc.access(p, 1) == 0; // X_OK
            }
        }

        void CloseFds(Dictionary<int, Prev> m)
        {
            foreach (var v in m.Values)
            {
                DropFd(ref v.StatFd);
                DropFd(ref v.IoFd);
            }
        }

        void DropFd(ref int fd)
        {
            if (fd < 0) return;
            Sys.Close(fd);
            fd = -1;
            OpenFds = Math.Max(OpenFds - 1, 0);
        }

        public void Dispose()
        {
            CloseFds(Prev_);
            CloseFds(Next);
            if (ProcFd >= 0) Sys.Close(ProcFd);
            ProcFd = -1;
        }

        /// Forget previous readings (a scan after a long pause would average
        /// rates over the whole pause). The period is kept: it follows the
        /// host's process count, not the client.
        public void Reset()
        {
            CloseFds(Prev_);
            Prev_.Clear();
            LastNs = 0;
            WindowS = 0;
        }

        /// Time from the last scan to the next one. A scan without rates (the
        /// first after a pause) is followed by one at the short period, so a
        /// client that just opened the box sees rates as soon as on a small host.
        public ulong PeriodNow() => WindowS == 0 ? PeriodSmallNs : PeriodNs;

        /// A scan is due at `now` (`slack`: how early a periodic caller may be).
        public bool Due(ulong nowNs, ulong slackNs) =>
            LastNs == 0 || Z.SatAddU(Z.SatSubU(nowNs, LastNs), slackNs) >= PeriodNow();

        /// Sort keys this host can answer.
        public bool[] Keys()
        {
            var k = new bool[KeyNames.Length];
            for (int i = 0; i < k.Length; i++) k[i] = true;
            k[(int)Key.Net] = Sys.IsMacos && NetOk;
            if (Sys.IsWindows) k[(int)Key.Energy] = false;
            return k;
        }

        public string KeysText()
        {
            var sb = new StringBuilder();
            var k = Keys();
            for (int i = 0; i < k.Length; i++)
            {
                if (!k[i]) continue;
                if (sb.Length > 0) sb.Append(',');
                sb.Append(KeyNames[i]);
            }
            return sb.ToString();
        }

        /// Read every process; rates are against the previous scan. `cpuW` is
        /// the CPU package power for the Linux energy estimate (null: none).
        public void Scan(ulong nowNs, double? cpuW)
        {
            double dt = LastNs > 0 && nowNs > LastNs ? (double)(nowNs - LastNs) / 1e9 : 0;
            List.Clear();
            Next.Clear();
            Unreadable = 0;
            if (Sys.IsLinux) ScanLinux(dt, cpuW);
            else if (Sys.IsMacos) ScanMac(dt);
            else if (Sys.IsWindows) ScanWin(dt);
            CloseFds(Prev_); // processes that are gone
            (Prev_, Next) = (Next, Prev_);
            WindowS = dt;
            LastNs = nowNs;
            PeriodNs = NextPeriod(PeriodNs, List.Count + Unreadable);
            if (Sys.IsMacos && nowNs < NetUntilNs && Z.SatSubU(nowNs, NetLastNs) >= 4900 * NsPerMs) SampleNet(nowNs);
            if (Sys.IsMacos && netRates.Count > 0 && nowNs < NetUntilNs)
            {
                foreach (var p in List)
                {
                    if (netRates.TryGetValue(p.Pid, out var r))
                    {
                        p.Rx = r.Item1;
                        p.Tx = r.Item2;
                    }
                }
            }
        }

        void ScanLinux(double dt, double? cpuW)
        {
            if (ProcFd < 0) return;
            var names = Sys.ListDir(Root);
            if (names == null) return;
            Dticks.Clear();
            ulong totalDticks = 0;
            var buf = new byte[1024];
            var ib = new byte[512];
            foreach (var name in names)
            {
                if (name.Length == 0 || !B.IsDigit(name[0])) continue;
                if (B.ParseI32(name) is not int pid) continue;
                // the previous reading; its fds move to the new one or stay for
                // CloseFds (a process that is gone)
                Prev_.TryGetValue(pid, out var oldp);
                // the stat fd kept from the last scan (a read fails once its
                // process is gone, even if the pid was reused), else open it
                int fd = -1;
                int len = -1;
                if (oldp != null && oldp.StatFd >= 0)
                {
                    fd = oldp.StatFd;
                    oldp.StatFd = -1;
                    len = PreadOnceLen(fd, buf);
                    if (len < 0)
                    {
                        Sys.Close(fd);
                        OpenFds = Math.Max(OpenFds - 1, 0);
                        fd = -1;
                    }
                }
                if (len < 0)
                {
                    fd = OpenAt(ProcFd, name, "stat");
                    if (fd < 0) continue;
                    len = PreadOnceLen(fd, buf);
                    if (len < 0 || OpenFds >= FdBudget)
                    {
                        Sys.Close(fd);
                        fd = -1;
                    }
                    else OpenFds++;
                }
                if (len < 0) continue;
                if (ParseStat(buf.AsSpan(0, len)) is not StatFields st)
                {
                    if (fd >= 0)
                    {
                        Sys.Close(fd);
                        OpenFds = Math.Max(OpenFds - 1, 0);
                    }
                    continue;
                }
                var p = new Proc { Pid = pid, Mem = st.RssPages * Page };
                p.SetName(st.Comm);
                bool same = oldp != null && oldp.Start == st.Start;
                Prev old = same ? oldp!.Clone() : new Prev { Start = 0, Cpu = 0 };
                var np = new Prev { Start = st.Start, Cpu = st.Ticks, StatFd = fd };
                ulong dtk = NoDticks;
                if (same)
                {
                    dtk = Z.SatSubU(st.Ticks, old.Cpu);
                    if (dt > 0)
                    {
                        totalDticks += dtk;
                        p.Cpu = (float)((double)dtk / 100.0 / dt * 100);
                    }
                }
                // storage I/O: readable for our own processes only; a denied
                // process is not retried. /proc/<pid>/io sums every thread and
                // costs as much as stat, so a process that used no CPU since the
                // last scan (it cannot have issued I/O) keeps its counters. Its
                // fd is kept like stat's (only for the same process: a reused
                // pid opens afresh)
                bool idle = same && st.Ticks == old.Cpu && !old.IoDenied;
                if (idle)
                {
                    np.Rd = old.Rd;
                    np.Wr = old.Wr;
                    np.IoDenied = old.IoDenied;
                    np.IoFd = old.IoFd;
                    oldp!.IoFd = -1;
                    if (dt > 0 && np.Rd != null)
                    {
                        p.Rd = 0;
                        p.Wr = 0;
                    }
                }
                else if (!(same && old.IoDenied))
                {
                    int ioLen = ReadIo(same ? oldp : null, name, ref np.IoFd, ib);
                    if (ioLen >= 0)
                    {
                        if (ParseIo(ib.AsSpan(0, ioLen)) is (ulong r1, ulong w1))
                        {
                            np.Rd = r1;
                            np.Wr = w1;
                            if (same && dt > 0 && old.Rd is ulong r0 && old.Wr is ulong w0)
                            {
                                p.Rd = (double)Z.SatSubU(r1, r0) / dt;
                                p.Wr = (double)Z.SatSubU(w1, w0) / dt;
                            }
                        }
                    }
                    else np.IoDenied = true;
                }
                else np.IoDenied = true;
                Next[pid] = np;
                List.Add(p);
                Dticks.Add(dtk);
            }
            // energy estimate: package power split by each process's CPU time
            if (cpuW is double w && totalDticks > 0 && dt > 0)
            {
                for (int i = 0; i < List.Count; i++)
                {
                    ulong d = Dticks[i];
                    if (d == NoDticks) continue;
                    double share = (double)d / (double)totalDticks;
                    List[i].Watts = (float)(share * w);
                }
            }
        }

        /// /proc/<pid>/io through the fd kept for the same process (`old`), else
        /// a fresh open. The fd is kept in `keep` (within the fd budget) only for
        /// a process seen before that used CPU: a process's first read does not
        /// keep one, so idle processes do not each pin an open file and its
        /// page-sized kernel buffer. A kept fd that fails (the process changed
        /// its credentials) is retried by a fresh open, as without kept fds.
        int ReadIo(Prev? old, string name, ref int keep, byte[] buf)
        {
            if (old != null && old.IoFd >= 0)
            {
                int kfd = old.IoFd;
                old.IoFd = -1;
                int n0 = PreadOnceLen(kfd, buf);
                if (n0 >= 0)
                {
                    keep = kfd;
                    return n0;
                }
                Sys.Close(kfd);
                OpenFds = Math.Max(OpenFds - 1, 0);
            }
            int fd = OpenAt(ProcFd, name, "io");
            if (fd < 0) return -1;
            int t = PreadOnceLen(fd, buf);
            if (t < 0)
            {
                Sys.Close(fd);
                return -1;
            }
            if (old != null && OpenFds < FdBudget)
            {
                keep = fd;
                OpenFds++;
            }
            else Sys.Close(fd);
            return t;
        }

        void ScanWin(double dt)
        {
            if (!Sys.IsWindows) return;
            Win.ScanProcs(ref winProcBuf, wp =>
            {
                int pid = (int)wp.Pid;
                var p = new Proc { Pid = pid, Mem = wp.Mem };
                string nm = wp.Name;
                if (nm.EndsWith(".exe", StringComparison.OrdinalIgnoreCase)) nm = nm.Substring(0, nm.Length - 4);
                p.SetName(B.FromUtf16(nm));
                var np = new Prev { Start = wp.Start, Cpu = wp.CpuNs, Rd = wp.Rd, Wr = wp.Wr };
                if (Prev_.TryGetValue(pid, out var old) && old.Start == np.Start && dt > 0)
                {
                    p.Cpu = (float)((double)Z.SatSubU(wp.CpuNs, old.Cpu) / 1e9 / dt * 100.0);
                    p.Rd = (double)Z.SatSubU(wp.Rd, old.Rd ?? 0) / dt;
                    p.Wr = (double)Z.SatSubU(wp.Wr, old.Wr ?? 0) / dt;
                }
                Next[pid] = np;
                List.Add(p);
            });
        }

        void ScanMac(double dt)
        {
            if (!Sys.IsMacos) return;
            int npids = Darwin.ListAllPids(ref pids);
            Darwin.RusageV6 ri = default; // reused across processes, as in Zig
            for (int i = 0; i < npids; i++)
            {
                int pid = pids[i];
                if (pid <= 0) continue;
                bool energyOk = true;
                if (Darwin.ProcPidRusage(pid, 6, &ri) != 0)
                {
                    energyOk = false;
                    // macOS before 14 has no v6: v4 lacks ri_energy_nj. Once v6
                    // worked, a failure means no access: skip the second call.
                    if (V6Ok || Darwin.ProcPidRusage(pid, 4, &ri) != 0)
                    {
                        Unreadable++;
                        continue;
                    }
                }
                if (energyOk) V6Ok = true;
                ulong cpuNs = Z.SatAddU(ri.F[0], ri.F[1]) * TbNum / TbDen;
                ulong? energy = energyOk && ri.F[40] > 0 ? ri.F[40] : ri.F[31] > 0 ? ri.F[31] : null;
                var p = new Proc { Pid = pid, Mem = ri.F[7] };
                var np = new Prev { Start = ri.F[8], Cpu = cpuNs, Rd = ri.F[16], Wr = ri.F[17], Energy = energy };
                if (Prev_.TryGetValue(pid, out var old) && old.Start == np.Start && dt > 0)
                {
                    p.Cpu = (float)((double)Z.SatSubU(cpuNs, old.Cpu) / 1e9 / dt * 100);
                    p.Rd = (double)Z.SatSubU(np.Rd.Value, old.Rd ?? 0) / dt;
                    p.Wr = (double)Z.SatSubU(np.Wr.Value, old.Wr ?? 0) / dt;
                    if (energy is ulong e && old.Energy is ulong e0)
                        p.Watts = (float)((double)Z.SatSubU(e, e0) / 1e9 / dt);
                }
                Next[pid] = np;
                List.Add(p);
            }
        }

        /// Per-process network bytes from one run of nettop (macOS). Its
        /// counters are per open socket, so a closed socket lowers a total:
        /// such deltas count as 0.
        void SampleNet(ulong nowNs)
        {
            if (!Sys.IsMacos || !NetOk) return;
            double dt = NetLastNs > 0 ? (double)(nowNs - NetLastNs) / 1e9 : 0;
            NetLastNs = nowNs;
            byte[] outBytes;
            try { outBytes = RunCapture(new[] { "/usr/bin/nettop", "-P", "-L", "1", "-x", "-n", "-J", "bytes_in,bytes_out" }, 1500); }
            catch (ZErr) { return; }
            var cur = new Dictionary<int, (ulong, ulong)>();
            netRates.Clear();
            foreach (var line in B.FromBytes(outBytes).Split('\n'))
            {
                if (ParseNettopLine(line) is not (int pid, ulong rx, ulong tx)) continue;
                cur[pid] = (rx, tx);
                if (dt > 0 && netPrev.TryGetValue(pid, out var p))
                    netRates[pid] = ((double)Z.SatSubU(rx, p.Item1) / dt, (double)Z.SatSubU(tx, p.Item2) / dt);
            }
            netPrev = cur;
        }

        /// Keep network sampling on while a client sorts by network.
        public void WantNet(ulong nowNs)
        {
            if (!Sys.IsMacos || !NetOk) return;
            bool was = nowNs < NetUntilNs;
            NetUntilNs = nowNs + 10 * NsPerS;
            if (!was)
            {
                NetLastNs = 0;
                SampleNet(nowNs);
            }
        }

        /// Answer: header, then the top `o.N` rows for `o.Key`.
        public void Write(Codec.Buf output, Opts o)
        {
            string hdr = "sort=" + KeyName(o.Key) + "\nkeys=" + KeysText() + "\nenergy=" + (EnergyEst ? "est" : "measured") +
                "\nprocs=" + Z.D(List.Count + Unreadable) + "\nunreadable=" + Z.D(Unreadable) + "\nwindow=" + Z.D(WindowS, 2) +
                "\ninterval=" + Z.D(PeriodNs / NsPerS) + "\n\n";
            if (hdr.Length > 256) throw new ZErr("NoSpaceLeft"); // Zig's 256-byte bufPrint
            output.Text(hdr);
            var top = TopN(List, o.Key, Math.Min(o.N, 500));
            byte* nb = stackalloc byte[64];
            int* mib = stackalloc int[3] { 1, 49, 0 }; // CTL_KERN, KERN_PROCARGS2, pid
            foreach (int i in top)
            {
                var p = List[i];
                string user = "";
                string args = "";
                if (Sys.IsLinux)
                {
                    if (ReadAt(ProcFd, Z.D(p.Pid) + "/status", 2048, false) is byte[] t)
                    {
                        if (ParseStatusUid(t) is uint uid) user = Users_.Name(uid);
                    }
                    if (o.Args)
                    {
                        if (ReadAt(ProcFd, Z.D(p.Pid) + "/cmdline", 512, true) is byte[] c) args = Cmdline(c, 512);
                    }
                }
                else if (Sys.IsMacos)
                {
                    int k = Darwin.ProcName(p.Pid, nb, 64);
                    if (k > 0) p.SetName(B.FromBytes(new ReadOnlySpan<byte>(nb, k)));
                    Darwin.BsdShortInfo si = default;
                    if (Darwin.ProcPidinfo(p.Pid, 13, 0, &si, sizeof(Darwin.BsdShortInfo)) == sizeof(Darwin.BsdShortInfo))
                    {
                        user = Users_.Name(si.Uid);
                        if (p.Name.Length == 0)
                        {
                            int n = 0;
                            while (n < 16 && si.Comm[n] != 0) n++;
                            p.SetName(B.FromBytes(new ReadOnlySpan<byte>(si.Comm, n)));
                        }
                    }
                    if (o.Args)
                    {
                        // the argument area includes the environment: it can be
                        // far over a page, and a short buffer fails the call
                        if (argsBuf.Length == 0) argsBuf = new byte[256 * 1024];
                        nuint len = (nuint)argsBuf.Length;
                        mib[2] = p.Pid;
                        int rc;
                        fixed (byte* ab = argsBuf) rc = Darwin.Sysctl(mib, 3, ab, &len, null, 0);
                        if (len > 0 && rc == 0) args = ProcArgs2(argsBuf.AsSpan(0, (int)len), 512);
                    }
                }
                else if (Sys.IsWindows)
                {
                    user = Win.UserOf((uint)p.Pid) ?? "";
                    if (o.Args)
                    {
                        string? cl = Win.CommandLine((uint)p.Pid, ref winCmdBuf);
                        if (cl != null) args = Sys.Utf8Prefix(cl, 512);
                    }
                }
                WriteRow(output, p, user, args);
            }
        }
    }

    /// Read a file under /proc. `all` false for files generated whole on each
    /// read (see Sys.PreadOnce); cmdline is read from the process's memory and
    /// keeps the read-all loop.
    static byte[]? ReadAt(int dirfd, string path, int cap, bool all)
    {
        if (dirfd < 0 || path.Length == 0) return null;
        int fd = OpenAt(dirfd, path);
        if (fd < 0) return null;
        try
        {
            var buf = new byte[cap];
            int n = all ? Sys.PreadAll(fd, buf) : Sys.PreadOnce(fd, buf);
            return buf.AsSpan(0, n).ToArray();
        }
        catch (ZErr) { return null; }
        finally { Sys.Close(fd); }
    }

    /// Run a program (no shell, empty environment, stdin and stderr on
    /// /dev/null) and collect its stdout, waiting at most `ms`.
    static byte[] RunCapture(string[] argv, ulong ms)
    {
        int* p = stackalloc int[2];
        if (Libc.pipe(p) != 0) throw new ZErr("Pipe");
        // the child gets the write end as its stdout only (dup2 clears CLOEXEC)
        Libc.fcntl(p[0], Libc.F_SETFD, Libc.FD_CLOEXEC);
        Libc.fcntl(p[1], Libc.F_SETFD, Libc.FD_CLOEXEC);
        var args = new nint[argv.Length + 1];
        byte* fa = stackalloc byte[256]; // posix_spawn_file_actions_t (a pointer on macOS, 80 bytes on glibc)
        int pid = 0;
        int rc;
        try
        {
            for (int i = 0; i < argv.Length; i++)
            {
                var z = Libc.Z(argv[i]);
                args[i] = (nint)NativeMemory.Alloc((nuint)z.Length);
                z.AsSpan().CopyTo(new Span<byte>((void*)args[i], z.Length));
            }
            byte** envp = stackalloc byte*[1];
            envp[0] = null;
            posix_spawn_file_actions_init(fa);
            posix_spawn_file_actions_adddup2(fa, p[1], 1);
            fixed (byte* dn = Libc.Z("/dev/null")) posix_spawn_file_actions_addopen(fa, 0, dn, Libc.O_RDWR, 0);
            posix_spawn_file_actions_adddup2(fa, 0, 2);
            fixed (nint* av = args) rc = posix_spawn(&pid, (byte*)args[0], fa, null, (byte**)av, envp);
            posix_spawn_file_actions_destroy(fa);
        }
        finally
        {
            foreach (var a in args) if (a != 0) NativeMemory.Free((void*)a);
            Sys.Close(p[1]);
        }
        var result = new List<byte>();
        try
        {
            if (rc != 0) throw new ZErr("Fork");
            ulong deadline = Sys.MonoNs() + ms * NsPerMs;
            var buf = new byte[8192];
            while (true)
            {
                ulong now = Sys.MonoNs();
                if (now >= deadline) break;
                PollFd pfd = new PollFd { fd = p[0], events = Libc.POLLIN };
                if (Libc.poll(&pfd, 1, (int)((deadline - now) / NsPerMs + 1)) <= 0) break;
                nint n;
                fixed (byte* bp = buf) n = Libc.read(p[0], bp, buf.Length);
                if (n <= 0) break;
                result.AddRange(new ReadOnlySpan<byte>(buf, 0, (int)n));
                if (result.Count > 4 << 20) break;
            }
            int st = 0;
            if (waitpid(pid, &st, 1) == 0) // WNOHANG
            {
                Libc.kill(pid, Libc.SIGKILL);
                waitpid(pid, &st, 0);
            }
        }
        finally { Sys.Close(p[0]); }
        return result.ToArray();
    }
}
