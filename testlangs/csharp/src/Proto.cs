// proto.zig: the daemon wire protocol (docs/PROTOCOL.md).
// Frame: u32 LE length N, then N bytes: u8 type, payload. All integers LE.
// Strings: u16 LE length + bytes.
using System;
using System.Buffers.Binary;
using System.Collections.Generic;
using System.Net;
using System.Net.Sockets;

namespace Vitals;

public static unsafe class Proto
{
    public const uint MaxFrame = 16 << 20;
    public const uint Version = 1;
    public const ushort PortDefault = 7788;
    public const int NONE = int.MinValue;

    public enum Req : byte
    {
        Info = (byte)'i',
        Subscribe = (byte)'s',
        Query = (byte)'q',
        Jobs = (byte)'j',
        JobSeries = (byte)'k',
        Procs = (byte)'p',
        Sensors = (byte)'n',
    }

    public enum Resp : byte
    {
        Info = (byte)'I',
        Directory = (byte)'D',
        Live = (byte)'L',
        Result = (byte)'R',
        Jobs = (byte)'J',
        Procs = (byte)'P',
        Sensors = (byte)'N',
        Err = (byte)'E',
    }

    /// Start a frame of type `ty` in b; returns the offset to pass to End.
    public static int Begin(Codec.Buf b, byte ty)
    {
        int at = b.Len;
        b.U32(0);
        b.Byte(ty);
        return at;
    }
    public static int Begin(Codec.Buf b, Resp ty) => Begin(b, (byte)ty);
    public static int Begin(Codec.Buf b, Req ty) => Begin(b, (byte)ty);

    public static void End(Codec.Buf b, int at)
    {
        uint n = checked((uint)(b.Len - at - 4));
        BinaryPrimitives.WriteUInt32LittleEndian(b.Data.AsSpan(at), n);
    }

    public static void Str16(Codec.Buf b, string s)
    {
        int n = Math.Min(s.Length, 65535);
        b.U16((ushort)n);
        b.Text(n == s.Length ? s : s.Substring(0, n));
    }

    public static string ReadStr16(ref Codec.Reader r)
    {
        ushort n = r.U16();
        return r.TakeStr(n);
    }

    /// Encode a query result ('R').
    public static void EncodeResult(Codec.Buf b, Store.Result res)
    {
        int at = Begin(b, Resp.Result);
        b.I64(res.Start);
        b.U32(res.Step);
        b.U32(checked((uint)res.Nb));
        Str16(b, res.Tier);
        b.U16(checked((ushort)res.Series.Length));
        foreach (var s in res.Series)
        {
            Str16(b, s.Name);
            b.U32(s.Scale == 0 ? 1 : s.Scale);
            foreach (var a in s.Aggs)
            {
                if (a.N == 0)
                {
                    b.I32(0);
                    b.I32(NONE);
                    b.I32(NONE);
                    b.I32(NONE);
                }
                else
                {
                    b.I32((int)Math.Min(a.N, int.MaxValue));
                    b.I32(Clamp32(a.Min));
                    b.I32(Clamp32(Sys.SatI64(Z.Round(a.Avg()!.Value))));
                    b.I32(Clamp32(a.Max));
                }
            }
        }
        End(b, at);
    }

    public static int Clamp32(long v) => (int)Math.Clamp(v, int.MinValue + 1L, int.MaxValue);

    /// Decoded 'R' frame. Values are scaled integers; NONE where n == 0.
    public struct Bucket
    {
        public int N, Min, Avg, Max;
    }
    public sealed class RSeries
    {
        public string Name = "";
        public uint Scale;
        public Bucket[] B = Array.Empty<Bucket>();
    }
    public sealed class RFrame
    {
        public long Start;
        public uint Step;
        public uint Nb;
        public string Tier = "";
        public RSeries[] Series = Array.Empty<RSeries>();

        public RSeries? Find(string name)
        {
            foreach (var s in Series) if (s.Name == name) return s;
            return null;
        }
    }

    /// Decode an 'R' payload (after the type byte).
    public static RFrame DecodeResult(byte[] data, int off, int len)
    {
        var r = new Codec.Reader(data, off, len);
        var f = new RFrame { Start = r.I64(), Step = r.U32(), Nb = r.U32() };
        f.Tier = ReadStr16(ref r);
        ushort ns = r.U16();
        f.Series = new RSeries[ns];
        for (int i = 0; i < ns; i++)
        {
            var s = new RSeries();
            s.Name = ReadStr16(ref r);
            s.Scale = r.U32();
            if ((ulong)f.Nb * 16 > (ulong)r.Rest) throw new ZErr("Corrupt");
            s.B = new Bucket[f.Nb];
            for (int k = 0; k < s.B.Length; k++) s.B[k] = new Bucket { N = r.I32(), Min = r.I32(), Avg = r.I32(), Max = r.I32() };
            f.Series[i] = s;
        }
        return f;
    }
    public static RFrame DecodeResult(byte[] payload) => DecodeResult(payload, 0, payload.Length);

    public static void EncodeQuery(Codec.Buf b, long start, long stop, uint step, IReadOnlyList<string> names)
    {
        int at = Begin(b, Req.Query);
        b.I64(start);
        b.I64(stop);
        b.U32(step);
        b.U16(checked((ushort)names.Count));
        foreach (var n in names) Str16(b, n);
        End(b, at);
    }

    /// Validate a client's query before any arithmetic on it (BadRange / TooLarge).
    public static void CheckQuery(long start, long stop, uint step, IReadOnlyList<string> names)
    {
        if (!Sys.SaneTime(start) || !Sys.SaneTime(stop) || stop <= start) throw new ZErr("BadRange");
        ulong span = (ulong)(stop - start);
        ulong st = Math.Max(step, 1u);
        if (span / st > 200_000) throw new ZErr("BadRange");
        ulong nb = (span + st - 1) / st;
        ulong size = 1 + 8 + 4 + 4 + 2 + 3 + 2;
        foreach (var nm in names) size += 2 + (ulong)nm.Length + 4 + nb * 16;
        if (size > MaxFrame) throw new ZErr("TooLarge");
    }

    // ------------------------------------------------------------ connections

    static bool IsLocalPath(string path)
    {
        if (path.Length == 0) return false;
        if (path[0] == '/' || path[0] == '.' || path[0] == '\\') return true;
        if (Sys.IsWindows && path.Length >= 3 && char.IsAsciiLetter(path[0]) && path[1] == ':' && (path[2] == '\\' || path[2] == '/'))
            return true;
        return false;
    }

    /// Connect to "unix:/path", "/path", "\\.\pipe\name" or "host:port" (default port 7788).
    /// Throws ZErr Resolve / Connect / NameTooLong.
    public static int Connect(string addr)
    {
        string path = addr;
        if (addr.StartsWith("unix:", StringComparison.Ordinal)) path = addr.Substring(5);
        if (IsLocalPath(path)) return ConnectUnix(path);
        string host = addr;
        string port = "7788";
        int colon = addr.LastIndexOf(':');
        if (colon >= 0)
        {
            host = addr.Substring(0, colon);
            port = addr.Substring(colon + 1);
        }
        host = B.Trim(host, "[]");
        if (host.Length + 1 > 256 || port.Length + 1 > 16) throw new ZErr("NameTooLong");
        IPAddress[] addrs;
        ushort p;
        try
        {
            if (B.ParseU16(port) is ushort pp) p = pp;
            else throw new ZErr("Resolve");
            if (IPAddress.TryParse(B.Real(host), out var ip)) addrs = new[] { ip };
            else addrs = Dns.GetHostAddresses(B.Real(host));
        }
        catch (SocketException) { throw new ZErr("Resolve"); }
        catch (ArgumentException) { throw new ZErr("Resolve"); }
        if (addrs.Length == 0) throw new ZErr("Resolve");
        foreach (var a in addrs)
        {
            var sa = SockAddr(a, p);
            int fam = a.AddressFamily == AddressFamily.InterNetworkV6 ? Libc.AF_INET6 : Libc.AF_INET;
            int fd = Libc.socket(fam, Libc.SOCK_STREAM, 0);
            if (fd < 0) continue;
            CloseOnExec(fd);
            NoSigpipe(fd);
            if (ConnectTimeout(fd, sa, 3000)) return fd;
            Sys.Close(fd);
        }
        throw new ZErr("Connect");
    }

    /// sockaddr_in / sockaddr_in6 bytes for this platform.
    public static byte[] SockAddr(IPAddress a, ushort port)
    {
        bool v6 = a.AddressFamily == AddressFamily.InterNetworkV6;
        var sa = new byte[v6 ? 28 : 16];
        if (Libc.IsMac)
        {
            sa[0] = (byte)sa.Length;
            sa[1] = (byte)(v6 ? Libc.AF_INET6 : Libc.AF_INET);
        }
        else
        {
            BinaryPrimitives.WriteUInt16LittleEndian(sa, (ushort)(v6 ? Libc.AF_INET6 : Libc.AF_INET));
        }
        BinaryPrimitives.WriteUInt16BigEndian(sa.AsSpan(2), port);
        var ab = a.GetAddressBytes();
        if (v6)
        {
            ab.CopyTo(sa, 8);
            BinaryPrimitives.WriteUInt32LittleEndian(sa.AsSpan(24), (uint)a.ScopeId);
        }
        else ab.CopyTo(sa, 4);
        return sa;
    }

    public static void CloseOnExec(int fd) => Libc.fcntl(fd, Libc.F_SETFD, Libc.FD_CLOEXEC);

    /// macOS has no MSG_NOSIGNAL; set SO_NOSIGPIPE (SIGPIPE is ignored anyway).
    public static void NoSigpipe(int fd)
    {
        if (!Libc.IsMac) return;
        int one = 1;
        Libc.setsockopt(fd, Libc.SOL_SOCKET, Libc.SO_NOSIGPIPE, &one, 4);
    }

    static bool ConnectTimeout(int fd, byte[] addr, int ms)
    {
        int fl = Libc.fcntl(fd, Libc.F_GETFL, 0);
        Libc.fcntl(fd, Libc.F_SETFL, fl | Libc.O_NONBLOCK);
        try
        {
            fixed (byte* p = addr)
            {
                if (Libc.connect(fd, p, (uint)addr.Length) == 0) return true;
            }
            if (Libc.Errno != Libc.EINPROGRESS) return false;
            var pfd = new PollFd { fd = fd, events = Libc.POLLOUT };
            if (Libc.poll(&pfd, 1, ms) <= 0) return false;
            int err = 0;
            uint elen = 4;
            Libc.getsockopt(fd, Libc.SOL_SOCKET, Libc.SO_ERROR, &err, &elen);
            return err == 0;
        }
        finally { Libc.fcntl(fd, Libc.F_SETFL, fl); }
    }

    /// sockaddr_un for `path`; ZErr NameTooLong when it does not fit.
    public static byte[] UnixAddr(string path)
    {
        int max = Libc.SUN_PATH_MAX;
        if (path.Length >= max) throw new ZErr("NameTooLong");
        var sa = new byte[2 + max];
        if (Libc.IsMac)
        {
            sa[0] = (byte)sa.Length;
            sa[1] = (byte)Libc.AF_UNIX;
        }
        else BinaryPrimitives.WriteUInt16LittleEndian(sa, (ushort)Libc.AF_UNIX);
        for (int i = 0; i < path.Length; i++) sa[2 + i] = (byte)path[i];
        return sa;
    }

    static int ConnectUnix(string path)
    {
        if (Sys.IsWindows)
        {
            if (WinPipe.IsPipePath(path)) return WinPipe.Connect(path);
            try { return WinPipe.Connect(path); }
            catch (ZErr)
            {
                if (!System.IO.File.Exists(B.Real(path))) throw;
            }
        }
        var sa = UnixAddr(path);
        int fd = Libc.socket(Libc.AF_UNIX, Libc.SOCK_STREAM, 0);
        if (fd < 0) throw new ZErr("Connect");
        CloseOnExec(fd);
        NoSigpipe(fd);
        fixed (byte* p = sa)
        {
            if (Libc.connect(fd, p, (uint)sa.Length) != 0)
            {
                Sys.Close(fd);
                throw new ZErr("Connect");
            }
        }
        return fd;
    }

    /// A frame already buffered: type and payload (Data[Off .. Off + Len]).
    public readonly struct Frame
    {
        public readonly byte Ty;
        public readonly byte[] Data;
        public readonly int Off, Len;
        public Frame(byte ty, byte[] data, int off, int len) { Ty = ty; Data = data; Off = off; Len = len; }
        public ReadOnlySpan<byte> Payload => Data.AsSpan(Off, Len);
        public byte[] Copy() => Data.AsSpan(Off, Len).ToArray();
        public string PayloadStr() => B.FromBytes(Data, Off, Len);
    }

    /// Blocking frame reader for clients.
    public sealed class Conn : IDisposable
    {
        public int Fd;
        public byte[] In = new byte[65536];
        public int InLen;
        public int Start;
        /// A write failed (EPIPE: the daemon closed first): the connection is lost.
        public bool Broken;

        public Conn(int fd) { Fd = fd; }

        public void Dispose()
        {
            if (Fd >= 0) Sys.Close(Fd);
            Fd = -1;
        }

        public void Send(ReadOnlySpan<byte> data)
        {
            try { Sys.WriteAll(Fd, data); }
            catch (ZErr)
            {
                Broken = true;
                throw;
            }
        }

        /// The next complete frame already buffered, if any. ZErr Corrupt on a bad length.
        public Frame? Poll()
        {
            int avail = InLen - Start;
            if (avail < 4) return null;
            uint n = BinaryPrimitives.ReadUInt32LittleEndian(In.AsSpan(Start));
            if (n == 0 || n > MaxFrame) throw new ZErr("Corrupt");
            if ((ulong)avail < 4 + (ulong)n) return null;
            var f = new Frame(In[Start + 4], In, Start + 5, (int)n - 1);
            Start += 4 + (int)n;
            return f;
        }

        /// Read more bytes from the socket. Invalidates payloads returned
        /// earlier. False on EOF; ZErr Timeout / Interrupted.
        public bool Fill(int timeoutMs)
        {
            if (Start > 0)
            {
                int rest = InLen - Start;
                Buffer.BlockCopy(In, Start, In, 0, rest);
                InLen = rest;
                Start = 0;
            }
            var pfd = new PollFd { fd = Fd, events = Libc.POLLIN };
            int pr = Libc.poll(&pfd, 1, timeoutMs);
            if (pr == 0) throw new ZErr("Timeout");
            if (pr < 0) throw new ZErr("Interrupted");
            if (In.Length - InLen < 65536) Array.Resize(ref In, Math.Max(In.Length * 2, InLen + 65536));
            nint k;
            fixed (byte* p = In) k = Libc.read(Fd, p + InLen, In.Length - InLen);
            if (k <= 0) return false;
            InLen += (int)k;
            return true;
        }

        /// Wait for a frame of type `want` (skipping others), returning a copy of its payload.
        public byte[] Await(Resp want, int timeoutMs)
        {
            while (true)
            {
                while (Poll() is Frame f)
                {
                    if (f.Ty == (byte)want) return f.Copy();
                    if (f.Ty == (byte)Resp.Err)
                    {
                        Sys.Eprint("vitals: server error: " + f.PayloadStr() + "\n");
                        throw new ZErr("ServerError");
                    }
                }
                if (!Fill(timeoutMs)) throw new ZErr("Closed");
            }
        }
    }
}
