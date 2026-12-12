// sys.zig: thin libc wrappers, time, paths, small text helpers.
// Paths and text are byte strings (see B.cs).
using System;
using System.Collections.Generic;
using System.Runtime.InteropServices;
using System.Text;

namespace Vitals;

public static unsafe class Sys
{
    public static readonly bool IsLinux = OperatingSystem.IsLinux();
    public static readonly bool IsMacos = OperatingSystem.IsMacOS();
    public static readonly bool IsWindows = OperatingSystem.IsWindows();

    /// errno -> Zig's sys.Error name
    public static ZErr ErrnoErr() => ErrnoErr(Libc.Errno);
    public static ZErr ErrnoErr(int e)
    {
        if (e == Libc.ENOENT) return new ZErr("NotFound");
        if (e == Libc.EEXIST) return new ZErr("Exists");
        if (e == Libc.EACCES || e == Libc.EPERM) return new ZErr("Access");
        return new ZErr("Sys");
    }

    public static int OpenRead(string path)
    {
        var z = Libc.Z(path);
        fixed (byte* p = z)
        {
            int fd = Libc.open(p, Libc.O_RDONLY | Libc.O_CLOEXEC, 0);
            if (fd < 0) throw ErrnoErr();
            return fd;
        }
    }

    /// open() with O_CLOEXEC added; throws ZErr.
    public static int OpenFlags(string path, int flags, int mode)
    {
        var z = Libc.Z(path);
        fixed (byte* p = z)
        {
            int fd = Libc.open(p, flags | Libc.O_CLOEXEC, mode);
            if (fd < 0) throw ErrnoErr();
            return fd;
        }
    }

    /// -1 instead of throwing.
    public static int TryOpenRead(string path)
    {
        var z = Libc.Z(path);
        fixed (byte* p = z) return Libc.open(p, Libc.O_RDONLY | Libc.O_CLOEXEC, 0);
    }

    public static void Close(int fd) => Libc.close(fd);

    /// One pread at offset 0 (whole-record /proc and sysfs files).
    public static int PreadOnce(int fd, byte[] buf)
    {
        fixed (byte* p = buf)
        {
            while (true)
            {
                nint r = Libc.pread(fd, p, buf.Length, 0);
                if (r < 0)
                {
                    if (Libc.Errno == Libc.EINTR) continue;
                    throw ErrnoErr();
                }
                return (int)r;
            }
        }
    }

    /// pread from offset 0 until the buffer is full or end of file.
    public static int PreadAll(int fd, byte[] buf)
    {
        int n = 0;
        fixed (byte* p = buf)
        {
            while (n < buf.Length)
            {
                nint r = Libc.pread(fd, p + n, buf.Length - n, n);
                if (r < 0)
                {
                    if (Libc.Errno == Libc.EINTR) continue;
                    throw ErrnoErr();
                }
                if (r == 0) break;
                n += (int)r;
            }
        }
        return n;
    }

    public static int ReadAt(int fd, byte[] buf, int off, int len, long at)
    {
        fixed (byte* p = buf)
        {
            while (true)
            {
                nint r = Libc.pread(fd, p + off, len, at);
                if (r < 0)
                {
                    if (Libc.Errno == Libc.EINTR) continue;
                    throw ErrnoErr();
                }
                return (int)r;
            }
        }
    }

    public static int Read(int fd, byte[] buf, int off, int len)
    {
        fixed (byte* p = buf)
        {
            while (true)
            {
                nint r = Libc.read(fd, p + off, len);
                if (r < 0)
                {
                    int e = Libc.Errno;
                    if (e == Libc.EINTR) continue;
                    if (e == Libc.EAGAIN) throw new ZErr("Sys");
                    throw ErrnoErr(e);
                }
                return (int)r;
            }
        }
    }

    public static void WriteAll(int fd, ReadOnlySpan<byte> data)
    {
        fixed (byte* p = data)
        {
            int off = 0;
            while (off < data.Length)
            {
                nint r = Libc.write(fd, p + off, data.Length - off);
                if (r < 0)
                {
                    if (Libc.Errno == Libc.EINTR) continue;
                    throw ErrnoErr();
                }
                off += (int)r;
            }
        }
    }

    public static void WriteAll(int fd, string s) => WriteAll(fd, B.ToBytes(s));

    /// .NET already ignores SIGPIPE process-wide (writes fail with EPIPE).
    public static void IgnoreSigpipe() { }

    /// Read a small file (sysfs attribute); trimmed content or null.
    public static string? ReadSmall(string path, int cap = 256)
    {
        int fd = TryOpenRead(path);
        if (fd < 0) return null;
        try
        {
            var buf = new byte[cap];
            int n;
            try { n = PreadAll(fd, buf); } catch (ZErr) { return null; }
            return B.Trim(B.FromBytes(buf, 0, n), " \t\r\n");
        }
        finally { Close(fd); }
    }

    /// Whole file as bytes; ZErr NotFound/Access/Sys; Sys when over `max`.
    public static byte[] ReadFileBytes(string path, int max)
    {
        int fd = OpenRead(path);
        try
        {
            var buf = new byte[65536];
            int off = 0;
            fixed (byte* _ = buf) { }
            while (true)
            {
                if (buf.Length - off < 65536) Array.Resize(ref buf, Math.Max(buf.Length * 2, off + 65536));
                int r;
                fixed (byte* p = buf)
                {
                    nint k = Libc.read(fd, p + off, buf.Length - off);
                    if (k < 0)
                    {
                        if (Libc.Errno == Libc.EINTR) continue;
                        throw ErrnoErr();
                    }
                    r = (int)k;
                }
                if (r == 0) break;
                off += r;
                if (off > max) throw new ZErr("Sys");
            }
            Array.Resize(ref buf, off);
            return buf;
        }
        finally { Close(fd); }
    }

    public static string ReadFileAlloc(string path, int max) => B.FromBytes(ReadFileBytes(path, max));

    /// fsync; on macOS F_FULLFSYNC first (flushes the drive cache too).
    public static int Fsync(int fd)
    {
        if (IsMacos && Libc.fcntl(fd, Libc.F_FULLFSYNC, 0) == 0) return 0;
        return Libc.fsync(fd);
    }

    public static void Mkdirp(string path)
    {
        if (path.Length >= 1024) throw new ZErr("NameTooLong");
        if (IsWindows)
        {
            try { System.IO.Directory.CreateDirectory(B.Real(path)); return; }
            catch (UnauthorizedAccessException) { throw new ZErr("Access"); }
            catch (Exception) { throw new ZErr("Sys"); }
        }
        for (int i = 1; i <= path.Length; i++)
        {
            if (i == path.Length || path[i] == '/')
            {
                var z = Libc.Z(path.Substring(0, i));
                fixed (byte* p = z)
                {
                    if (Libc.mkdir(p, 0x1c0) != 0)
                    {
                        int e = Libc.Errno;
                        if (e != Libc.EEXIST) throw ErrnoErr(e);
                    }
                }
            }
        }
    }

    public static void FsyncDir(string dir)
    {
        if (IsWindows) return;
        if (dir.Length >= 1024) return;
        var z = Libc.Z(dir);
        fixed (byte* p = z)
        {
            int fd = Libc.open(p, Libc.O_RDONLY | Libc.O_CLOEXEC | Libc.O_DIRECTORY, 0);
            if (fd < 0) return;
            Fsync(fd);
            Libc.close(fd);
        }
    }

    public static void FsyncPath(string path)
    {
        int fd = IsWindows ? OpenFlags(path, Libc.O_RDWR, 0) : OpenRead(path);
        try { if (Fsync(fd) != 0) throw ErrnoErr(); }
        finally { Close(fd); }
    }

    /// Write dir/name atomically: temp file, fsync, rename, fsync dir.
    public static void WriteAtomic(string dir, string name, ReadOnlySpan<byte> data)
    {
        string tmp = dir + "/.tmp-" + name;
        string fin = dir + "/" + name;
        if (tmp.Length >= 1024 || fin.Length >= 1024) throw new ZErr("NameTooLong");
        int fd = OpenFlags(tmp, Libc.O_WRONLY | Libc.O_CREAT | Libc.O_TRUNC, 0x180);
        try
        {
            try
            {
                WriteAll(fd, data);
                if (Fsync(fd) != 0) throw ErrnoErr();
            }
            finally { Close(fd); }
            if (!Rename(tmp, fin)) throw ErrnoErr();
        }
        catch
        {
            Unlink(tmp);
            throw;
        }
        FsyncDir(dir);
    }

    public static bool Rename(string from, string to)
    {
        if (IsWindows)
        {
            try { System.IO.File.Move(B.Real(from), B.Real(to), overwrite: true); return true; }
            catch (Exception) { WinFd.LastErrno = Libc.EIO; return false; }
        }
        var a = Libc.Z(from);
        var b = Libc.Z(to);
        fixed (byte* pa = a)
        fixed (byte* pb = b)
            return Libc.rename(pa, pb) == 0;
    }

    public static void Unlink(string path)
    {
        if (IsWindows)
        {
            try { System.IO.File.Delete(B.Real(path)); } catch (Exception) { }
            return;
        }
        var z = Libc.Z(path);
        fixed (byte* p = z) Libc.unlink(p);
    }

    public static bool Exists(string path)
    {
        if (IsWindows)
        {
            string r = B.Real(path);
            return System.IO.File.Exists(r) || System.IO.Directory.Exists(r);
        }
        var z = Libc.Z(path);
        fixed (byte* p = z) return Libc.access(p, 0) == 0;
    }

    public static long? FileSize(string path)
    {
        int fd = TryOpenRead(path);
        if (fd < 0) return null;
        try
        {
            long end = Libc.lseek(fd, 0, Libc.SEEK_END);
            if (end < 0) return null;
            return end;
        }
        finally { Close(fd); }
    }

    /// Modification time in ns, or null.
    public static Int128? MtimeNs(string path)
    {
        try
        {
            var fi = new System.IO.FileInfo(B.Real(path));
            if (!fi.Exists && !System.IO.Directory.Exists(B.Real(path))) return null;
            var t = System.IO.File.GetLastWriteTimeUtc(B.Real(path));
            return (Int128)(t - DateTime.UnixEpoch).Ticks * 100;
        }
        catch (Exception) { return null; }
    }

    /// Directory entry names (byte strings), without . and ..; null if the
    /// directory cannot be opened. Entries come in the OS's order, as readdir.
    public static List<string>? ListDir(string path)
    {
        try
        {
            var r = new List<string>();
            foreach (var e in System.IO.Directory.EnumerateFileSystemEntries(B.Real(path)))
            {
                int slash = Math.Max(e.LastIndexOf('/'), e.LastIndexOf('\\'));
                r.Add(B.FromUtf16(slash >= 0 ? e.Substring(slash + 1) : e));
            }
            return r;
        }
        catch (Exception) { return null; }
    }

    public static Int128 NowNs()
    {
        if (IsWindows) return (Int128)(DateTime.UtcNow - DateTime.UnixEpoch).Ticks * 100;
        Timespec ts;
        Libc.clock_gettime(Libc.CLOCK_REALTIME, &ts);
        return (Int128)ts.sec * 1_000_000_000 + ts.nsec;
    }

    public static long Now()
    {
        if (IsWindows) return DateTimeOffset.UtcNow.ToUnixTimeSeconds();
        Timespec ts;
        Libc.clock_gettime(Libc.CLOCK_REALTIME, &ts);
        return ts.sec;
    }

    public static ulong MonoNs()
    {
        if (IsWindows) return Win.MonoNs();
        Timespec ts;
        Libc.clock_gettime(Libc.CLOCK_MONOTONIC, &ts);
        return (ulong)ts.sec * 1_000_000_000UL + (ulong)ts.nsec;
    }

    public static ulong ThreadCpuNs()
    {
        if (IsWindows) return Win.ThreadCpuNs();
        return (ulong)Libc.ClockNs(Libc.CLOCK_THREAD_CPUTIME_ID);
    }

    /// (userUs, sysUs, maxRssKib)
    public static (long userUs, long sysUs, long maxRssKib) Rusage()
    {
        if (IsWindows) return Win.Rusage();
        byte* ru = stackalloc byte[256];
        new Span<byte>(ru, 256).Clear();
        Libc.getrusage(0, ru);
        long userUs = *(long*)ru * 1000000L + *(int*)(ru + 8);
        long sysUs = *(long*)(ru + 16) * 1000000L + *(int*)(ru + 24);
        long maxrss = *(long*)(ru + 32);
        long rssKib = IsMacos ? Z.DivFloor(maxrss, 1024) : maxrss;
        return (userUs, sysUs, rssKib);
    }

    public static string? Getenv(string name)
    {
        var v = Environment.GetEnvironmentVariable(name);
        return v == null ? null : B.FromUtf16(v);
    }

    public static void SleepMs(ulong ms) => System.Threading.Thread.Sleep(TimeSpan.FromMilliseconds(ms));

    /// Host name up to the first dot ("localhost" on error).
    public static string Hostname()
    {
        if (IsWindows) return Win.Hostname();
        var buf = new byte[256];
        fixed (byte* p = buf)
        {
            if (Libc.gethostname(p, (nuint)buf.Length) != 0) return "localhost";
        }
        int n = Array.IndexOf(buf, (byte)0);
        if (n < 0) n = buf.Length;
        string s = B.FromBytes(buf, 0, n);
        int dot = s.IndexOf('.');
        return dot >= 0 ? s.Substring(0, dot) : s;
    }

    // struct ifaddrs: next, name, flags (uint, padded), addr, netmask, ...
    static IEnumerable<(string name, byte[] addr)> IfAddrs()
    {
        nint head = 0;
        var list = new List<(string, byte[])>();
        if (Libc.getifaddrs(&head) != 0) return list;
        try
        {
            for (nint it = head; it != 0; it = *(nint*)it)
            {
                byte* namep = (byte*)*(nint*)(it + 8);
                nint addr = *(nint*)(it + 24);
                if (addr == 0) continue;
                int len = 0;
                while (namep[len] != 0) len++;
                string name = B.FromBytes(new ReadOnlySpan<byte>(namep, len));
                var a = new byte[16];
                new ReadOnlySpan<byte>((byte*)addr, 16).CopyTo(a);
                list.Add((name, a));
            }
        }
        finally { Libc.freeifaddrs(head); }
        return list;
    }

    static int Family(byte[] a) => IsMacos ? a[1] : a[0];

    /// First IPv4 address of interface `name` as dotted text, or null.
    public static string? Ipv4Of(string name)
    {
        if (IsWindows)
        {
            foreach (var (idx, ip) in Win.Ipv4Addrs())
                if (idx == name) return ip;
            return null;
        }
        foreach (var (n, a) in IfAddrs())
        {
            if (n != name) continue;
            if (Family(a) != 2) continue;
            return $"{a[4]}.{a[5]}.{a[6]}.{a[7]}";
        }
        return null;
    }

    /// True when `addr` ("host:port" or "host") names this machine.
    public static bool IsLocalAddr(string addr)
    {
        int i = addr.LastIndexOf(':');
        string host = i >= 0 ? addr.Substring(0, i) : addr;
        if (host == "localhost" || host.StartsWith("127.", StringComparison.Ordinal)) return true;
        if (IsWindows)
        {
            foreach (var (_, ip) in Win.Ipv4Addrs())
                if (ip == host) return true;
            return false;
        }
        foreach (var (_, a) in IfAddrs())
        {
            if (Family(a) != 2) continue;
            if ($"{a[4]}.{a[5]}.{a[6]}.{a[7]}" == host) return true;
        }
        return false;
    }

    /// Float to i64 that cannot panic: NaN is 0, out-of-range values saturate.
    public static long SatI64(double v)
    {
        if (double.IsNaN(v)) return 0;
        if (v >= 9223372036854775808.0) return long.MaxValue;
        if (v <= -9223372036854775808.0) return long.MinValue;
        return (long)v;
    }

    /// Float to an index clamped to [0, max] (NaN is 0).
    public static long ClampUsize(double v, long max)
    {
        if (double.IsNaN(v) || v <= 0) return 0;
        if (v >= (double)max) return max;
        return (long)v;
    }

    public const long SaneTimeLimit = 1L << 62;
    public static bool SaneTime(long t) => t > -SaneTimeLimit && t < SaneTimeLimit;

    /// Longest prefix of at most `max` bytes not ending inside a UTF-8 sequence.
    public static string Utf8Prefix(string s, int max)
    {
        if (s.Length <= max) return s;
        int n = max;
        while (n > 0 && (s[n] & 0xC0) == 0x80) n--;
        return s.Substring(0, n);
    }

    /// Zig fmtCut: `s` cut to `cap` bytes; a cut text ends with "…".
    public static string FmtCut(int cap, string s)
    {
        if (s.Length <= cap) return s;
        string ell = B.U("…");
        if (cap < ell.Length)
        {
            // what Zig's fixed writer holds is the first `cap` bytes
            return Utf8Prefix(s.Substring(0, cap), Math.Max(cap - 1, 0));
        }
        int keep = Utf8Prefix(s.Substring(0, cap), cap - ell.Length).Length;
        return s.Substring(0, keep) + ell;
    }

    public static void Eprint(string s)
    {
        try { WriteAll(2, s); } catch (ZErr) { }
    }

    /// Parse a duration like 30s, 15m, 12h, 7d, 2w, 3mo, 1y -> seconds.
    public static long? ParseDuration(string s)
    {
        if (s.Length == 0) return null;
        int i = 0;
        while (i < s.Length && B.IsDigit(s[i])) i++;
        if (i == 0) return null;
        long? n = B.ParseI64(s.Substring(0, i));
        if (n == null) return null;
        string unit = s.Substring(i);
        long mult;
        if (unit.Length == 0 || unit == "s") mult = 1;
        else if (unit == "m" || unit == "min") mult = 60;
        else if (unit == "h") mult = 3600;
        else if (unit == "d") mult = 86400;
        else if (unit == "w") mult = 7 * 86400;
        else if (unit == "mo") mult = 30 * 86400;
        else if (unit == "y") mult = 365 * 86400;
        else return null;
        try { return checked(n.Value * mult); } catch (OverflowException) { return null; }
    }

    /// struct tm, read field by field from libc's layout (same on macOS and
    /// Linux for the int fields; gmtoff and zone follow).
    public struct Tm
    {
        public int sec, min, hour, mday, mon, year, wday, yday, isdst;
        public long gmtoff;
    }

    static Tm ReadTm(byte* p) => new Tm
    {
        sec = ((int*)p)[0],
        min = ((int*)p)[1],
        hour = ((int*)p)[2],
        mday = ((int*)p)[3],
        mon = ((int*)p)[4],
        year = ((int*)p)[5],
        wday = ((int*)p)[6],
        yday = ((int*)p)[7],
        isdst = ((int*)p)[8],
        gmtoff = *(long*)(p + 40),
    };

    public static Tm LocalTm(long t)
    {
        if (IsWindows)
        {
            long wt = Math.Clamp(t, -62_135_596_800 + 86400, 253_402_300_799 - 86400);
            var dto = DateTimeOffset.FromUnixTimeSeconds(wt).ToLocalTime();
            return new Tm
            {
                sec = dto.Second,
                min = dto.Minute,
                hour = dto.Hour,
                mday = dto.Day,
                mon = dto.Month - 1,
                year = dto.Year - 1900,
                wday = (int)dto.DayOfWeek,
                yday = dto.DayOfYear - 1,
                isdst = TimeZoneInfo.Local.IsDaylightSavingTime(dto) ? 1 : 0,
                gmtoff = (long)dto.Offset.TotalSeconds,
            };
        }
        long tt = Math.Clamp(t, -62_167_219_200 + 86400, 253_402_300_799 - 86400);
        byte* tm = stackalloc byte[64];
        new Span<byte>(tm, 64).Clear();
        Libc.localtime_r(&tt, tm);
        return ReadTm(tm);
    }

    /// "2026-12-06 14:05" in local time.
    public static string FmtLocal(long t)
    {
        var tm = LocalTm(t);
        return $"{Z.D0(tm.year + 1900, 4)}-{Z.D0(tm.mon + 1, 2)}-{Z.D0(tm.mday, 2)} {Z.D0(tm.hour, 2)}:{Z.D0(tm.min, 2)}";
    }

    public static long Mktime(int year, int mon, int mday, int hour, int min, int sec)
    {
        if (IsWindows)
        {
            try
            {
                var dt = new DateTime(year + 1900, mon + 1, mday, hour, min, sec, DateTimeKind.Local);
                return new DateTimeOffset(dt).ToUnixTimeSeconds();
            }
            catch (ArgumentOutOfRangeException) { return -1; }
        }
        byte* tm = stackalloc byte[64];
        new Span<byte>(tm, 64).Clear();
        int* ip = (int*)tm;
        ip[0] = sec;
        ip[1] = min;
        ip[2] = hour;
        ip[3] = mday;
        ip[4] = mon;
        ip[5] = year;
        ip[8] = -1;
        return Libc.mktime(tm);
    }

    /// Parse an absolute time: epoch seconds, "YYYY-MM-DD", "YYYY-MM-DDTHH:MM[:SS]" (local).
    public static long? ParseTime(string s, long nowS)
    {
        if (ParseDuration(s) is long d)
        {
            if (s.IndexOfAny("smhdwy".ToCharArray()) < 0 && d > 1_000_000_000) return d;
            return nowS - d;
        }
        if (s.Length < 10 || s[4] != '-' || s[7] != '-') return null;
        int? y = B.ParseI32(s.Substring(0, 4)), mo = B.ParseI32(s.Substring(5, 2)), da = B.ParseI32(s.Substring(8, 2));
        if (y == null || mo == null || da == null) return null;
        int hour = 0, min = 0, sec = 0;
        if (s.Length >= 16 && (s[10] == 'T' || s[10] == ' '))
        {
            int? h = B.ParseI32(s.Substring(11, 2)), mi = B.ParseI32(s.Substring(14, 2));
            if (h == null || mi == null) return null;
            hour = h.Value;
            min = mi.Value;
            if (s.Length >= 19) sec = B.ParseI32(s.Substring(17, 2)) ?? 0;
        }
        return Mktime(y.Value - 1900, mo.Value - 1, da.Value, hour, min, sec);
    }

    public static string HumanBytes(double n)
    {
        string[] units = { "B", "KiB", "MiB", "GiB", "TiB" };
        double v = n;
        int i = 0;
        while (Math.Abs(v) >= 1024 && i + 1 < units.Length)
        {
            v /= 1024;
            i++;
        }
        if (i == 0) return Z.D(v, 0) + " B";
        return Z.D(v, 1) + " " + units[i];
    }
}

/// Buffered stdout writer for CLI output (sys.Out). Numbers are formatted
/// straight into the buffer.
public sealed class Out
{
    readonly int fd;
    readonly byte[] buf = new byte[65536];
    int n;

    public Out(int fd = 1) { this.fd = fd; }

    public void Write(string s)
    {
        if (s.Length > buf.Length - n) Flush();
        if (s.Length > buf.Length)
        {
            try { Sys.WriteAll(fd, B.ToBytes(s)); } catch (ZErr) { }
            return;
        }
        n += B.ToBytes(s, buf.AsSpan(n));
    }

    public void Print(string s) => Write(s);

    /// Room for `len` more bytes (len <= the buffer size).
    Span<byte> Room(int len)
    {
        if (len > buf.Length - n) Flush();
        return buf.AsSpan(n);
    }

    public void Byte(char c)
    {
        if (n == buf.Length) Flush();
        buf[n++] = (byte)c;
    }

    /// "{d}" / "{d:.prec}" of an f64
    public void F(double v, int prec = -1)
    {
        int w = ZigFmt.Format(Room(ZigFmt.MaxLen(prec)), v, prec); // Room may flush: n after it
        n += w;
    }

    /// "{d}" of an integer
    public void I(long v)
    {
        v.TryFormat(Room(20), out int w, default, System.Globalization.CultureInfo.InvariantCulture);
        n += w;
    }

    /// "{d:0>w}" of a non-negative integer
    public void D0(long v, int w)
    {
        var d = Room(Math.Max(w, 20));
        v.TryFormat(d, out int len, default, System.Globalization.CultureInfo.InvariantCulture);
        if (len < w)
        {
            d.Slice(0, len).CopyTo(d.Slice(w - len));
            d.Slice(0, w - len).Fill((byte)'0');
            len = w;
        }
        n += len;
    }

    public void Flush()
    {
        try { Sys.WriteAll(fd, buf.AsSpan(0, n)); } catch (ZErr) { }
        n = 0;
    }
}
