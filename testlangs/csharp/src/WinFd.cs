// Windows virtual file-descriptor table, Win32 file I/O + LockFileEx,
// Winsock2 sockets + WSAPoll, and Named Pipe IPC (modeled on src/win/pipe.rs
// and src/win/net.rs in Rust bedside).
using System;
using System.Buffers.Binary;
using System.Collections.Concurrent;
using System.Collections.Generic;
using System.IO;
using System.Net;
using System.Net.Sockets;
using System.Runtime.InteropServices;
using System.Text;
using System.Threading;

namespace Vitals;

public static unsafe class WinFd
{
    [ThreadStatic] public static int LastErrno;

    enum Kind { File, Socket, PipeListener }

    sealed class Entry
    {
        public Kind Kind;
        public nint Handle; // File
        public bool Append;
        public Socket? Sock; // Socket
        public WinPipeListener? PipeListener; // PipeListener
        public bool NonBlocking;
        public readonly object IoLock = new();
    }

    static readonly object tableLock = new();
    static Entry?[] slots = new Entry?[64];

    static int Alloc(Entry e)
    {
        lock (tableLock)
        {
            for (int i = 3; i < slots.Length; i++)
            {
                if (slots[i] == null)
                {
                    slots[i] = e;
                    return i;
                }
            }
            int old = slots.Length;
            Array.Resize(ref slots, old * 2);
            slots[old] = e;
            return old;
        }
    }

    static Entry? Get(int fd)
    {
        if (fd < 3) return null;
        lock (tableLock)
        {
            return fd < slots.Length ? slots[fd] : null;
        }
    }

    static Entry? Take(int fd)
    {
        if (fd < 3) return null;
        lock (tableLock)
        {
            if (fd >= slots.Length) return null;
            var e = slots[fd];
            slots[fd] = null;
            return e;
        }
    }

    public static int MapWin32Err(uint e) => e switch
    {
        Win.ERROR_FILE_NOT_FOUND or Win.ERROR_PATH_NOT_FOUND => Libc.ENOENT,
        Win.ERROR_ACCESS_DENIED => Libc.EACCES,
        Win.ERROR_FILE_EXISTS or Win.ERROR_ALREADY_EXISTS => Libc.EEXIST,
        Win.ERROR_LOCK_VIOLATION => Libc.EAGAIN,
        Win.ERROR_BROKEN_PIPE => Libc.EPIPE,
        _ => Libc.EIO,
    };

    public static int MapSocketErr(SocketError se) => se switch
    {
        SocketError.WouldBlock => Libc.EAGAIN,
        SocketError.InProgress or SocketError.AlreadyInProgress => Libc.EINPROGRESS,
        SocketError.AddressAlreadyInUse => Libc.EADDRINUSE,
        SocketError.ConnectionRefused => Libc.ECONNREFUSED,
        SocketError.ConnectionReset or SocketError.ConnectionAborted or SocketError.Shutdown => Libc.EPIPE,
        SocketError.AccessDenied => Libc.EACCES,
        SocketError.Interrupted => Libc.EINTR,
        _ => Libc.EIO,
    };

    static string PathFromZ(byte* p)
    {
        int n = 0;
        while (p[n] != 0) n++;
        string s = Encoding.UTF8.GetString(p, n);
        if (s == "/dev/null") return "NUL";
        return s;
    }

    public static int Open(byte* pathZ, int flags, int mode)
    {
        string path = PathFromZ(pathZ);
        int accMode = flags & 3;
        bool creat = (flags & Libc.O_CREAT) != 0;
        bool trunc = (flags & Libc.O_TRUNC) != 0;
        bool excl = (flags & Libc.O_EXCL) != 0;
        bool append = (flags & Libc.O_APPEND) != 0;

        uint access = accMode switch
        {
            Libc.O_WRONLY => append ? (Win.FILE_APPEND_DATA | Win.GENERIC_WRITE) : Win.GENERIC_WRITE,
            Libc.O_RDWR => Win.GENERIC_READ | Win.GENERIC_WRITE,
            _ => Win.GENERIC_READ,
        };
        uint disp;
        if (creat && excl) disp = Win.CREATE_NEW;
        else if (creat && trunc) disp = Win.CREATE_ALWAYS;
        else if (creat) disp = Win.OPEN_ALWAYS;
        else if (trunc) disp = Win.TRUNCATE_EXISTING;
        else disp = Win.OPEN_EXISTING;

        uint share = Win.FILE_SHARE_READ | Win.FILE_SHARE_WRITE | Win.FILE_SHARE_DELETE;
        nint h;
        fixed (char* wp = path)
            h = Win.CreateFileW(wp, access, share, null, disp, Win.FILE_ATTRIBUTE_NORMAL, 0);
        if (h == Win.INVALID_HANDLE_VALUE)
        {
            LastErrno = MapWin32Err((uint)Marshal.GetLastPInvokeError());
            return -1;
        }
        return Alloc(new Entry { Kind = Kind.File, Handle = h, Append = append });
    }

    public static int Close(int fd)
    {
        if (fd < 3) return 0;
        var e = Take(fd);
        if (e == null)
        {
            LastErrno = Libc.EBADF;
            return -1;
        }
        switch (e.Kind)
        {
            case Kind.File:
                if (e.Handle != 0 && e.Handle != Win.INVALID_HANDLE_VALUE) Win.CloseHandle(e.Handle);
                break;
            case Kind.Socket:
                try { e.Sock?.Close(); } catch { }
                break;
            case Kind.PipeListener:
                try { e.PipeListener?.Dispose(); } catch { }
                break;
        }
        return 0;
    }

    static nint StdHandle(int fd) => fd switch
    {
        0 => Win.GetStdHandle(Win.STD_INPUT_HANDLE),
        1 => Win.GetStdHandle(Win.STD_OUTPUT_HANDLE),
        2 => Win.GetStdHandle(Win.STD_ERROR_HANDLE),
        _ => 0,
    };

    public static nint Read(int fd, byte* buf, nint n)
    {
        if (n <= 0) return 0;
        if (fd >= 0 && fd <= 2)
        {
            nint h = StdHandle(fd);
            uint got = 0;
            if (Win.ReadFile(h, buf, (uint)Math.Min(n, int.MaxValue), &got, null) == 0)
            {
                uint err = (uint)Marshal.GetLastPInvokeError();
                if (err == Win.ERROR_BROKEN_PIPE) return 0;
                LastErrno = MapWin32Err(err);
                return -1;
            }
            return (nint)got;
        }
        var e = Get(fd);
        if (e == null) { LastErrno = Libc.EBADF; return -1; }
        if (e.Kind == Kind.File)
        {
            uint got = 0;
            if (Win.ReadFile(e.Handle, buf, (uint)Math.Min(n, int.MaxValue), &got, null) == 0)
            {
                uint err = (uint)Marshal.GetLastPInvokeError();
                if (err == Win.ERROR_BROKEN_PIPE) return 0;
                LastErrno = MapWin32Err(err);
                return -1;
            }
            return (nint)got;
        }
        if (e.Kind == Kind.Socket && e.Sock != null)
        {
            try
            {
                int r = e.Sock.Receive(new Span<byte>(buf, (int)Math.Min(n, int.MaxValue)), SocketFlags.None);
                return r;
            }
            catch (SocketException se)
            {
                if (se.SocketErrorCode == SocketError.ConnectionReset || se.SocketErrorCode == SocketError.ConnectionAborted)
                    return 0;
                LastErrno = MapSocketErr(se.SocketErrorCode);
                return -1;
            }
            catch (ObjectDisposedException)
            {
                LastErrno = Libc.EBADF;
                return -1;
            }
        }
        LastErrno = Libc.EBADF;
        return -1;
    }

    public static nint Write(int fd, byte* buf, nint n)
    {
        if (n <= 0) return 0;
        if (fd >= 0 && fd <= 2)
        {
            nint h = StdHandle(fd);
            uint written = 0;
            if (Win.WriteFile(h, buf, (uint)Math.Min(n, int.MaxValue), &written, null) == 0)
            {
                LastErrno = MapWin32Err((uint)Marshal.GetLastPInvokeError());
                return -1;
            }
            return (nint)written;
        }
        var e = Get(fd);
        if (e == null) { LastErrno = Libc.EBADF; return -1; }
        if (e.Kind == Kind.File)
        {
            uint written = 0;
            if (e.Append)
            {
                lock (e.IoLock)
                {
                    Win.OVERLAPPED ov = default;
                    ov.Offset = 0xFFFFFFFF;
                    ov.OffsetHigh = 0xFFFFFFFF;
                    if (Win.WriteFile(e.Handle, buf, (uint)Math.Min(n, int.MaxValue), &written, &ov) == 0)
                    {
                        LastErrno = MapWin32Err((uint)Marshal.GetLastPInvokeError());
                        return -1;
                    }
                }
            }
            else
            {
                if (Win.WriteFile(e.Handle, buf, (uint)Math.Min(n, int.MaxValue), &written, null) == 0)
                {
                    LastErrno = MapWin32Err((uint)Marshal.GetLastPInvokeError());
                    return -1;
                }
            }
            return (nint)written;
        }
        if (e.Kind == Kind.Socket && e.Sock != null)
        {
            try
            {
                int w = e.Sock.Send(new ReadOnlySpan<byte>(buf, (int)Math.Min(n, int.MaxValue)), SocketFlags.None);
                return w;
            }
            catch (SocketException se)
            {
                LastErrno = MapSocketErr(se.SocketErrorCode);
                return -1;
            }
            catch (ObjectDisposedException)
            {
                LastErrno = Libc.EBADF;
                return -1;
            }
        }
        LastErrno = Libc.EBADF;
        return -1;
    }

    public static nint Pread(int fd, byte* buf, nint n, long off)
    {
        var e = Get(fd);
        if (e == null || e.Kind != Kind.File) { LastErrno = Libc.EBADF; return -1; }
        lock (e.IoLock)
        {
            long cur = 0;
            if (Win.SetFilePointerEx(e.Handle, 0, &cur, 1) == 0)
            {
                LastErrno = MapWin32Err((uint)Marshal.GetLastPInvokeError());
                return -1;
            }
            long np = 0;
            if (Win.SetFilePointerEx(e.Handle, off, &np, 0) == 0)
            {
                LastErrno = MapWin32Err((uint)Marshal.GetLastPInvokeError());
                return -1;
            }
            uint got = 0;
            int ok = Win.ReadFile(e.Handle, buf, (uint)Math.Min(n, int.MaxValue), &got, null);
            uint err = ok == 0 ? (uint)Marshal.GetLastPInvokeError() : 0;
            Win.SetFilePointerEx(e.Handle, cur, &np, 0);
            if (ok == 0) { LastErrno = MapWin32Err(err); return -1; }
            return (nint)got;
        }
    }

    public static nint Pwrite(int fd, byte* buf, nint n, long off)
    {
        var e = Get(fd);
        if (e == null || e.Kind != Kind.File) { LastErrno = Libc.EBADF; return -1; }
        lock (e.IoLock)
        {
            long cur = 0;
            if (Win.SetFilePointerEx(e.Handle, 0, &cur, 1) == 0)
            {
                LastErrno = MapWin32Err((uint)Marshal.GetLastPInvokeError());
                return -1;
            }
            long np = 0;
            if (Win.SetFilePointerEx(e.Handle, off, &np, 0) == 0)
            {
                LastErrno = MapWin32Err((uint)Marshal.GetLastPInvokeError());
                return -1;
            }
            uint written = 0;
            int ok = Win.WriteFile(e.Handle, buf, (uint)Math.Min(n, int.MaxValue), &written, null);
            uint err = ok == 0 ? (uint)Marshal.GetLastPInvokeError() : 0;
            Win.SetFilePointerEx(e.Handle, cur, &np, 0);
            if (ok == 0) { LastErrno = MapWin32Err(err); return -1; }
            return (nint)written;
        }
    }

    public static long Lseek(int fd, long off, int whence)
    {
        var e = Get(fd);
        if (e == null || e.Kind != Kind.File) { LastErrno = Libc.EBADF; return -1; }
        long np = 0;
        if (Win.SetFilePointerEx(e.Handle, off, &np, (uint)whence) == 0)
        {
            LastErrno = MapWin32Err((uint)Marshal.GetLastPInvokeError());
            return -1;
        }
        return np;
    }

    public static int Fsync(int fd)
    {
        var e = Get(fd);
        if (e == null || e.Kind != Kind.File) { LastErrno = Libc.EBADF; return -1; }
        if (Win.FlushFileBuffers(e.Handle) == 0)
        {
            LastErrno = MapWin32Err((uint)Marshal.GetLastPInvokeError());
            return -1;
        }
        return 0;
    }

    public static int Ftruncate(int fd, long len)
    {
        var e = Get(fd);
        if (e == null || e.Kind != Kind.File) { LastErrno = Libc.EBADF; return -1; }
        lock (e.IoLock)
        {
            long cur = 0;
            Win.SetFilePointerEx(e.Handle, 0, &cur, 1);
            long np = 0;
            if (Win.SetFilePointerEx(e.Handle, len, &np, 0) == 0 || Win.SetEndOfFile(e.Handle) == 0)
            {
                LastErrno = MapWin32Err((uint)Marshal.GetLastPInvokeError());
                Win.SetFilePointerEx(e.Handle, cur, &np, 0);
                return -1;
            }
            Win.SetFilePointerEx(e.Handle, Math.Min(cur, len), &np, 0);
            return 0;
        }
    }

    public static int Flock(int fd, int op)
    {
        var e = Get(fd);
        if (e == null || e.Kind != Kind.File) { LastErrno = Libc.EBADF; return -1; }
        Win.OVERLAPPED ov = default;
        if ((op & Libc.LOCK_UN) != 0)
        {
            if (Win.UnlockFileEx(e.Handle, 0, 1, 0, &ov) == 0)
            {
                LastErrno = MapWin32Err((uint)Marshal.GetLastPInvokeError());
                return -1;
            }
            return 0;
        }
        uint flags = 0;
        if ((op & Libc.LOCK_EX) != 0) flags |= Win.LOCKFILE_EXCLUSIVE_LOCK;
        if ((op & Libc.LOCK_NB) != 0) flags |= Win.LOCKFILE_FAIL_IMMEDIATELY;
        if (Win.LockFileEx(e.Handle, flags, 0, 1, 0, &ov) == 0)
        {
            LastErrno = MapWin32Err((uint)Marshal.GetLastPInvokeError());
            return -1;
        }
        return 0;
    }

    public static int Fcntl(int fd, int cmd, int arg)
    {
        if (cmd == Libc.F_GETFD || cmd == Libc.F_SETFD) return 0;
        var e = Get(fd);
        if (e == null) { LastErrno = Libc.EBADF; return -1; }
        if (cmd == Libc.F_GETFL) return e.NonBlocking ? Libc.O_NONBLOCK : 0;
        if (cmd == Libc.F_SETFL)
        {
            bool nb = (arg & Libc.O_NONBLOCK) != 0;
            e.NonBlocking = nb;
            if (e.Kind == Kind.Socket && e.Sock != null)
            {
                try { e.Sock.Blocking = !nb; } catch { }
            }
            else if (e.Kind == Kind.PipeListener && e.PipeListener != null)
            {
                try { e.PipeListener.SetNonBlocking(nb); } catch { }
            }
            return 0;
        }
        return 0;
    }

    // ------------------------------------------------------------ sockets & pipes

    public static (Socket a, Socket b) TcpPair()
    {
        using var listener = new Socket(AddressFamily.InterNetwork, SocketType.Stream, ProtocolType.Tcp);
        listener.Bind(new IPEndPoint(IPAddress.Loopback, 0));
        listener.Listen(4);
        var ep = (IPEndPoint)listener.LocalEndPoint!;
        var a = new Socket(AddressFamily.InterNetwork, SocketType.Stream, ProtocolType.Tcp);
        a.Connect(ep);
        var me = (IPEndPoint)a.LocalEndPoint!;
        while (true)
        {
            var b = listener.Accept();
            if (b.RemoteEndPoint is IPEndPoint peer && peer.Port == me.Port && peer.Address.Equals(me.Address))
            {
                a.NoDelay = true;
                b.NoDelay = true;
                a.SendBufferSize = 65536;
                a.ReceiveBufferSize = 65536;
                b.SendBufferSize = 65536;
                b.ReceiveBufferSize = 65536;
                return (a, b);
            }
            b.Close();
        }
    }

    public static int WrapSocket(Socket s) => Alloc(new Entry { Kind = Kind.Socket, Sock = s });
    public static int WrapPipeListener(WinPipeListener l) => Alloc(new Entry { Kind = Kind.PipeListener, PipeListener = l });

    public static int Pipe(int* fds)
    {
        try
        {
            var (a, b) = TcpPair();
            fds[0] = WrapSocket(a);
            fds[1] = WrapSocket(b);
            return 0;
        }
        catch (SocketException se)
        {
            LastErrno = MapSocketErr(se.SocketErrorCode);
            return -1;
        }
    }

    public static int SocketPair(int* fds) => Pipe(fds);

    public static int SocketCreate(int domain, int type, int proto)
    {
        try
        {
            AddressFamily af = domain == Libc.AF_INET6 ? AddressFamily.InterNetworkV6
                : domain == Libc.AF_UNIX ? AddressFamily.Unix
                : AddressFamily.InterNetwork;
            ProtocolType pt = af == AddressFamily.Unix ? ProtocolType.Unspecified : ProtocolType.Tcp;
            var s = new Socket(af, SocketType.Stream, pt);
            return WrapSocket(s);
        }
        catch (SocketException se)
        {
            LastErrno = MapSocketErr(se.SocketErrorCode);
            return -1;
        }
    }

    static EndPoint? ParseSockAddr(byte* addr, uint len)
    {
        if (len < 2) return null;
        ushort fam = BinaryPrimitives.ReadUInt16LittleEndian(new ReadOnlySpan<byte>(addr, 2));
        if (fam == Libc.AF_INET && len >= 16)
        {
            ushort port = BinaryPrimitives.ReadUInt16BigEndian(new ReadOnlySpan<byte>(addr + 2, 2));
            var ip = new IPAddress(new ReadOnlySpan<byte>(addr + 4, 4));
            return new IPEndPoint(ip, port);
        }
        if (fam == Libc.AF_INET6 && len >= 28)
        {
            ushort port = BinaryPrimitives.ReadUInt16BigEndian(new ReadOnlySpan<byte>(addr + 2, 2));
            var ip = new IPAddress(new ReadOnlySpan<byte>(addr + 8, 16));
            uint scope = BinaryPrimitives.ReadUInt32LittleEndian(new ReadOnlySpan<byte>(addr + 24, 4));
            ip.ScopeId = scope;
            return new IPEndPoint(ip, port);
        }
        if (fam == Libc.AF_UNIX && len > 2)
        {
            int max = (int)len - 2;
            int n = 0;
            while (n < max && addr[2 + n] != 0) n++;
            string path = Encoding.UTF8.GetString(addr + 2, n);
            return new UnixDomainSocketEndPoint(path);
        }
        return null;
    }

    public static int Bind(int fd, byte* addr, uint len)
    {
        var e = Get(fd);
        if (e == null || e.Kind != Kind.Socket || e.Sock == null) { LastErrno = Libc.EBADF; return -1; }
        var ep = ParseSockAddr(addr, len);
        if (ep == null) { LastErrno = Libc.EINVAL; return -1; }
        try
        {
            e.Sock.Bind(ep);
            return 0;
        }
        catch (SocketException se)
        {
            LastErrno = MapSocketErr(se.SocketErrorCode);
            return -1;
        }
    }

    public static int Listen(int fd, int backlog)
    {
        var e = Get(fd);
        if (e == null || e.Kind != Kind.Socket || e.Sock == null) { LastErrno = Libc.EBADF; return -1; }
        try
        {
            e.Sock.Listen(backlog);
            return 0;
        }
        catch (SocketException se)
        {
            LastErrno = MapSocketErr(se.SocketErrorCode);
            return -1;
        }
    }

    public static int Accept(int fd)
    {
        var e = Get(fd);
        if (e == null) { LastErrno = Libc.EBADF; return -1; }
        if (e.Kind == Kind.PipeListener && e.PipeListener != null)
        {
            var s = e.PipeListener.TryAccept();
            if (s == null) { LastErrno = Libc.EAGAIN; return -1; }
            return WrapSocket(s);
        }
        if (e.Kind == Kind.Socket && e.Sock != null)
        {
            try
            {
                var c = e.Sock.Accept();
                try { c.NoDelay = true; } catch { }
                return WrapSocket(c);
            }
            catch (SocketException se)
            {
                LastErrno = MapSocketErr(se.SocketErrorCode);
                return -1;
            }
        }
        LastErrno = Libc.EBADF;
        return -1;
    }

    public static int Connect(int fd, byte* addr, uint len)
    {
        var e = Get(fd);
        if (e == null || e.Kind != Kind.Socket || e.Sock == null) { LastErrno = Libc.EBADF; return -1; }
        var ep = ParseSockAddr(addr, len);
        if (ep == null) { LastErrno = Libc.EINVAL; return -1; }
        try
        {
            e.Sock.Connect(ep);
            return 0;
        }
        catch (SocketException se)
        {
            if (e.NonBlocking && (se.SocketErrorCode == SocketError.WouldBlock || se.SocketErrorCode == SocketError.InProgress))
            {
                LastErrno = Libc.EINPROGRESS;
                return -1;
            }
            LastErrno = MapSocketErr(se.SocketErrorCode);
            return -1;
        }
    }

    public static int Shutdown(int fd, int how)
    {
        var e = Get(fd);
        if (e == null || e.Kind != Kind.Socket || e.Sock == null) { LastErrno = Libc.EBADF; return -1; }
        try
        {
            e.Sock.Shutdown(how == Libc.SHUT_RD ? SocketShutdown.Receive : how == Libc.SHUT_WR ? SocketShutdown.Send : SocketShutdown.Both);
            return 0;
        }
        catch (SocketException se)
        {
            LastErrno = MapSocketErr(se.SocketErrorCode);
            return -1;
        }
    }

    public static int GetSockOpt(int fd, int level, int name, void* val, uint* len)
    {
        var e = Get(fd);
        if (e == null || e.Kind != Kind.Socket || e.Sock == null) { LastErrno = Libc.EBADF; return -1; }
        if (level == Libc.SOL_SOCKET && name == Libc.SO_ERROR && *len >= 4)
        {
            try
            {
                int err = (int)(e.Sock.GetSocketOption(SocketOptionLevel.Socket, SocketOptionName.Error) ?? 0);
                *(int*)val = err;
                *len = 4;
                return 0;
            }
            catch (SocketException se)
            {
                *(int*)val = (int)se.SocketErrorCode;
                *len = 4;
                return 0;
            }
        }
        return 0;
    }

    public static int SetSockOpt(int fd, int level, int name, void* val, uint len)
    {
        var e = Get(fd);
        if (e == null || e.Kind != Kind.Socket || e.Sock == null) { LastErrno = Libc.EBADF; return -1; }
        try
        {
            if (level == Libc.SOL_SOCKET && name == Libc.SO_REUSEADDR && len >= 4)
                e.Sock.SetSocketOption(SocketOptionLevel.Socket, SocketOptionName.ReuseAddress, *(int*)val != 0);
            else if (level == Libc.SOL_SOCKET && name == Libc.SO_RCVBUF && len >= 4)
                e.Sock.ReceiveBufferSize = *(int*)val;
            else if (level == Libc.SOL_SOCKET && name == Libc.SO_SNDBUF && len >= 4)
                e.Sock.SendBufferSize = *(int*)val;
            return 0;
        }
        catch (SocketException se)
        {
            LastErrno = MapSocketErr(se.SocketErrorCode);
            return -1;
        }
    }

    public static int GetSockName(int fd, byte* addr, uint* len)
    {
        var e = Get(fd);
        if (e == null || e.Kind != Kind.Socket || e.Sock == null) { LastErrno = Libc.EBADF; return -1; }
        if (e.Sock.LocalEndPoint is IPEndPoint ep)
        {
            var sa = Proto.SockAddr(ep.Address, (ushort)ep.Port);
            int copy = Math.Min((int)*len, sa.Length);
            sa.AsSpan(0, copy).CopyTo(new Span<byte>(addr, copy));
            *len = (uint)sa.Length;
            return 0;
        }
        LastErrno = Libc.EINVAL;
        return -1;
    }

    public static int Poll(PollFd* fds, nuint n, int timeoutMs)
    {
        int count = (int)n;
        if (count == 0)
        {
            if (timeoutMs > 0) Thread.Sleep(timeoutMs);
            return 0;
        }
        var wsa = new Win.WSAPOLLFD[count];
        bool anyValid = false;
        for (int i = 0; i < count; i++)
        {
            fds[i].revents = 0;
            int fd = fds[i].fd;
            if (fd < 0)
            {
                wsa[i].fd = -1;
                continue;
            }
            var e = Get(fd);
            nint h = -1;
            if (e != null)
            {
                if (e.Kind == Kind.Socket && e.Sock != null) h = e.Sock.Handle;
                else if (e.Kind == Kind.PipeListener && e.PipeListener != null) h = e.PipeListener.NotifyHandle;
            }
            if (h == -1)
            {
                wsa[i].fd = -1;
                fds[i].revents = Libc.POLLNVAL;
                continue;
            }
            anyValid = true;
            short ev = 0;
            if ((fds[i].events & Libc.POLLIN) != 0) ev |= Win.WSA_POLLIN;
            if ((fds[i].events & Libc.POLLOUT) != 0) ev |= Win.WSA_POLLOUT;
            wsa[i].fd = h;
            wsa[i].events = ev;
        }
        if (!anyValid)
        {
            if (timeoutMs > 0) Thread.Sleep(timeoutMs);
            return 0;
        }
        int rc;
        fixed (Win.WSAPOLLFD* wp = wsa)
            rc = Win.WSAPoll(wp, (uint)count, timeoutMs);
        if (rc <= 0) return rc;
        int ready = 0;
        for (int i = 0; i < count; i++)
        {
            short r = wsa[i].revents;
            if (r == 0) continue;
            short outEv = 0;
            if ((r & Win.WSA_POLLIN) != 0) outEv |= Libc.POLLIN;
            if ((r & Win.WSA_POLLOUT) != 0) outEv |= Libc.POLLOUT;
            if ((r & Win.WSA_POLLERR) != 0) outEv |= Libc.POLLERR;
            if ((r & Win.WSA_POLLHUP) != 0) outEv |= Libc.POLLHUP;
            if ((r & Win.WSA_POLLNVAL) != 0) outEv |= Libc.POLLNVAL;
            fds[i].revents = outEv;
            if (outEv != 0) ready++;
        }
        return ready;
    }
}

/// Windows Named Pipe IPC bridged to loopback TCP sockets so the daemon and
/// TUI event loops poll sockets uniformly with WSAPoll (matching src/win/pipe.rs).
public static unsafe class WinPipe
{
    const string Prefix = @"\\.\pipe\";
    const int BufSize = 32 << 10;
    const uint PipeBufSize = 64 << 10;

    public static bool IsPipePath(string addr) =>
        addr.StartsWith(Prefix, StringComparison.OrdinalIgnoreCase) ||
        addr.StartsWith("//./pipe/", StringComparison.OrdinalIgnoreCase);

    public static string PipeName(string addr)
    {
        if (addr.StartsWith(Prefix, StringComparison.OrdinalIgnoreCase)) return addr;
        if (addr.StartsWith("//./pipe/", StringComparison.OrdinalIgnoreCase))
            return Prefix + addr.Substring(9).Replace('/', '\\');
        var sb = new StringBuilder(Prefix);
        sb.Append("vitals-cs-");
        int lim = Math.Min(addr.Length, 200);
        for (int i = 0; i < lim; i++)
        {
            char c = addr[i];
            sb.Append(c == '\\' || c == '/' || c == ':' ? '-' : c);
        }
        return sb.ToString();
    }

    public static string DefaultPipeName()
    {
        string who = Win.MySid() ?? Environment.GetEnvironmentVariable("USERNAME") ?? "user";
        return Prefix + "vitals-cs-" + who;
    }

    internal static nint CreateEvent()
    {
        nint h = Win.CreateEventW(null, 1, 0, null);
        if (h == 0) throw new ZErr("Sys");
        return h;
    }

    internal static bool Signalled(nint ev) => Win.WaitForSingleObject(ev, 0) == Win.WAIT_OBJECT_0;

    internal static int PipeIo(nint pipe, nint ev, nint stop, bool read, byte[] buf, int off, int len)
    {
        Win.OVERLAPPED ov = default;
        ov.hEvent = ev;
        fixed (byte* p = buf)
        {
            int ok = read
                ? Win.ReadFile(pipe, p + off, (uint)len, null, &ov)
                : Win.WriteFile(pipe, p + off, (uint)len, null, &ov);
            if (ok == 0)
            {
                uint err = (uint)Marshal.GetLastPInvokeError();
                if (err != Win.ERROR_IO_PENDING) return -1;
                nint* hs = stackalloc nint[2];
                hs[0] = ev;
                hs[1] = stop;
                if (Win.WaitForMultipleObjects(2, hs, 0, Win.INFINITE) != Win.WAIT_OBJECT_0)
                    Win.CancelIoEx(pipe, &ov);
            }
            uint got = 0;
            if (Win.GetOverlappedResult(pipe, &ov, &got, 1) == 0) return -1;
            return (int)got;
        }
    }

    sealed class SharedPipe
    {
        public readonly nint Pipe;
        public readonly nint Stop;
        int refs = 2;
        public SharedPipe(nint pipe, nint stop) { Pipe = pipe; Stop = stop; }
        public void Release()
        {
            if (Interlocked.Decrement(ref refs) == 0)
            {
                Win.CloseHandle(Pipe);
                Win.CloseHandle(Stop);
            }
        }
    }

    internal static void Bridge(nint pipe, Socket sock)
    {
        nint stop = CreateEvent();
        var sp = new SharedPipe(pipe, stop);
        sock.ReceiveTimeout = 5000;

        // pipe -> socket
        var tIn = new Thread(() =>
        {
            nint ev = 0;
            try
            {
                ev = CreateEvent();
                var buf = new byte[BufSize];
                while (true)
                {
                    int n = PipeIo(sp.Pipe, ev, sp.Stop, true, buf, 0, buf.Length);
                    if (n <= 0) break;
                    int sent = 0;
                    while (sent < n)
                    {
                        int k = sock.Send(buf, sent, n - sent, SocketFlags.None);
                        if (k <= 0) goto done;
                        sent += k;
                    }
                }
            done:;
            }
            catch { }
            finally
            {
                try { sock.Shutdown(SocketShutdown.Send); } catch { }
                Win.SetEvent(sp.Stop);
                if (ev != 0) Win.CloseHandle(ev);
                sp.Release();
            }
        });
        tIn.IsBackground = true;
        tIn.Name = "pipe-in";

        // socket -> pipe
        var tOut = new Thread(() =>
        {
            nint ev = 0;
            try
            {
                ev = CreateEvent();
                var buf = new byte[BufSize];
                while (true)
                {
                    int n;
                    try { n = sock.Receive(buf, 0, buf.Length, SocketFlags.None); }
                    catch (SocketException se) when (se.SocketErrorCode == SocketError.TimedOut || se.SocketErrorCode == SocketError.WouldBlock || se.SocketErrorCode == SocketError.Interrupted)
                    {
                        if (Signalled(sp.Stop)) break;
                        continue;
                    }
                    if (n <= 0) break;
                    int off = 0;
                    while (off < n)
                    {
                        int k = PipeIo(sp.Pipe, ev, sp.Stop, false, buf, off, n - off);
                        if (k <= 0) goto done;
                        off += k;
                    }
                }
            done:;
            }
            catch { }
            finally
            {
                Win.SetEvent(sp.Stop);
                try { sock.Shutdown(SocketShutdown.Both); } catch { }
                try { sock.Close(); } catch { }
                if (ev != 0) Win.CloseHandle(ev);
                sp.Release();
            }
        });
        tOut.IsBackground = true;
        tOut.Name = "pipe-out";

        tIn.Start();
        tOut.Start();
    }

    static bool CheckOwner(nint h)
    {
        void* owner = null, sd = null;
        uint r = Win.GetSecurityInfo(h, Win.SE_KERNEL_OBJECT, Win.OWNER_SECURITY_INFORMATION, &owner, null, null, null, &sd);
        if (r != 0) return false;
        string? who;
        try { who = Win.SidString(owner); }
        finally { if (sd != null) Win.LocalFree(sd); }
        string? me = Win.MySid();
        return who != null && (who == me || who == "S-1-5-32-544" || who == "S-1-5-18");
    }

    public static int Connect(string addr)
    {
        string name = PipeName(addr);
        nint h = Win.INVALID_HANDLE_VALUE;
        for (int tries = 0; tries < 6; tries++)
        {
            fixed (char* wp = name)
            {
                h = Win.CreateFileW(
                    wp,
                    Win.GENERIC_READ | Win.GENERIC_WRITE,
                    0,
                    null,
                    Win.OPEN_EXISTING,
                    Win.FILE_FLAG_OVERLAPPED | Win.SECURITY_SQOS_PRESENT | Win.SECURITY_IDENTIFICATION,
                    0);
            }
            if (h != Win.INVALID_HANDLE_VALUE) break;
            uint err = (uint)Marshal.GetLastPInvokeError();
            if (err == Win.ERROR_PIPE_BUSY && tries < 5)
            {
                fixed (char* wp = name) Win.WaitNamedPipeW(wp, 1000);
                continue;
            }
            throw new ZErr("Connect");
        }
        if (h == Win.INVALID_HANDLE_VALUE) throw new ZErr("Connect");
        if (!CheckOwner(h))
        {
            Win.CloseHandle(h);
            throw new ZErr("Access");
        }
        try
        {
            var (a, b) = WinFd.TcpPair();
            Bridge(h, b);
            return WinFd.WrapSocket(a);
        }
        catch
        {
            Win.CloseHandle(h);
            throw new ZErr("Connect");
        }
    }

    internal static void* OwnerOnlySd()
    {
        string? sid = Win.MySid();
        if (sid == null) return null;
        string sddl = $"D:P(A;;GA;;;SY)(A;;GA;;;{sid})";
        void* sd = null;
        fixed (char* sp = sddl)
        {
            if (Win.ConvertStringSecurityDescriptorToSecurityDescriptorW(sp, Win.SDDL_REVISION_1, &sd, null) == 0)
                return null;
        }
        return sd;
    }

    internal static nint CreateInstance(string name, void* sd, bool first, out bool inUse)
    {
        inUse = false;
        Win.SECURITY_ATTRIBUTES sa = default;
        sa.nLength = (uint)sizeof(Win.SECURITY_ATTRIBUTES);
        sa.lpSecurityDescriptor = sd;
        sa.bInheritHandle = 0;
        uint open = Win.PIPE_ACCESS_DUPLEX | Win.FILE_FLAG_OVERLAPPED | (first ? Win.FILE_FLAG_FIRST_PIPE_INSTANCE : 0);
        nint h;
        fixed (char* wp = name)
        {
            h = Win.CreateNamedPipeW(
                wp, open, Win.PIPE_TYPE_BYTE | Win.PIPE_REJECT_REMOTE_CLIENTS,
                Win.PIPE_UNLIMITED_INSTANCES, PipeBufSize, PipeBufSize, 0, sd != null ? &sa : null);
        }
        if (h == Win.INVALID_HANDLE_VALUE)
        {
            uint err = (uint)Marshal.GetLastPInvokeError();
            if (first && err == Win.ERROR_ACCESS_DENIED) inUse = true;
            return Win.INVALID_HANDLE_VALUE;
        }
        return h;
    }
}

public sealed unsafe class WinPipeListener : IDisposable
{
    readonly Socket notify;
    readonly Socket poke;
    readonly ConcurrentQueue<Socket> queue = new();
    readonly nint stop;
    readonly Thread thread;
    bool disposed;

    public nint NotifyHandle => notify.Handle;

    WinPipeListener(Socket notify, Socket poke, nint stop, string name, void* sd, nint first)
    {
        this.notify = notify;
        this.poke = poke;
        this.stop = stop;
        nint sdPtr = (nint)sd;
        thread = new Thread(() => Serve(name, (void*)sdPtr, first))
        {
            IsBackground = true,
            Name = "pipe-listen",
        };
        thread.Start();
    }

    public static WinPipeListener Bind(string addr)
    {
        string name = WinPipe.PipeName(addr);
        void* sd = WinPipe.OwnerOnlySd();
        nint first = WinPipe.CreateInstance(name, sd, true, out bool inUse);
        if (first == Win.INVALID_HANDLE_VALUE)
        {
            if (sd != null) Win.LocalFree(sd);
            throw new ZErr(inUse ? "AlreadyRunning" : "Bind");
        }
        try
        {
            var (notify, poke) = WinFd.TcpPair();
            nint stop = WinPipe.CreateEvent();
            return new WinPipeListener(notify, poke, stop, name, sd, first);
        }
        catch
        {
            Win.CloseHandle(first);
            if (sd != null) Win.LocalFree(sd);
            throw new ZErr("Bind");
        }
    }

    public void SetNonBlocking(bool nb) => notify.Blocking = !nb;

    public Socket? TryAccept()
    {
        var b = new byte[1];
        try
        {
            int n = notify.Receive(b, 0, 1, SocketFlags.None);
            if (n <= 0) return null;
        }
        catch (SocketException)
        {
            return null;
        }
        return queue.TryDequeue(out var s) ? s : null;
    }

    void Serve(string name, void* sd, nint cur)
    {
        nint ev = 0;
        byte[] one = { 1 };
        try
        {
            ev = WinPipe.CreateEvent();
            nint* hs = stackalloc nint[2];
            hs[0] = ev;
            hs[1] = stop;
            while (true)
            {
                Win.OVERLAPPED ov = default;
                ov.hEvent = ev;
                bool connected;
                if (Win.ConnectNamedPipe(cur, &ov) != 0)
                {
                    connected = true;
                }
                else
                {
                    uint err = (uint)Marshal.GetLastPInvokeError();
                    if (err == Win.ERROR_PIPE_CONNECTED) connected = true;
                    else if (err == Win.ERROR_IO_PENDING)
                    {
                        uint n = 0;
                        if (Win.WaitForMultipleObjects(2, hs, 0, Win.INFINITE) != Win.WAIT_OBJECT_0)
                        {
                            Win.CancelIoEx(cur, &ov);
                            Win.GetOverlappedResult(cur, &ov, &n, 1);
                            return;
                        }
                        connected = Win.GetOverlappedResult(cur, &ov, &n, 1) != 0;
                    }
                    else connected = false;
                }
                nint next = Win.INVALID_HANDLE_VALUE;
                while (true)
                {
                    next = WinPipe.CreateInstance(name, sd, false, out _);
                    if (next != Win.INVALID_HANDLE_VALUE) break;
                    if (Win.WaitForSingleObject(stop, 1000) == Win.WAIT_OBJECT_0) return;
                }
                nint client = cur;
                cur = next;
                if (!connected)
                {
                    Win.CloseHandle(client);
                    continue;
                }
                try
                {
                    var (a, b) = WinFd.TcpPair();
                    WinPipe.Bridge(client, b);
                    queue.Enqueue(a);
                    poke.Send(one, 0, 1, SocketFlags.None);
                }
                catch
                {
                    Win.CloseHandle(client);
                }
            }
        }
        catch { }
        finally
        {
            if (cur != Win.INVALID_HANDLE_VALUE) Win.CloseHandle(cur);
            if (ev != 0) Win.CloseHandle(ev);
            if (sd != null) Win.LocalFree(sd);
        }
    }

    public void Dispose()
    {
        if (disposed) return;
        disposed = true;
        Win.SetEvent(stop);
        try { poke.Close(); } catch { }
        try { notify.Close(); } catch { }
        try { thread.Join(500); } catch { }
        Win.CloseHandle(stop);
        while (queue.TryDequeue(out var s)) { try { s.Close(); } catch { } }
    }
}
