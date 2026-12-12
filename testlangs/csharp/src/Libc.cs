// libc through P/Invoke. Zig's vitals talks to libc directly (sys.zig);
// vitals-cs does the same for file descriptors, sockets, poll, the
// terminal and the clock, so the daemon and TUI keep Zig's single poll
// loop over raw fds. Constants that differ between macOS and Linux are
// picked at start-up.
using System;
using System.Runtime.InteropServices;

namespace Vitals;

[StructLayout(LayoutKind.Sequential)]
public struct PollFd
{
    public int fd;
    public short events;
    public short revents;
}

[StructLayout(LayoutKind.Sequential)]
public struct Timespec
{
    public long sec;
    public long nsec;
}

public static unsafe partial class Libc
{
    const string L = "libc";

    public static readonly bool IsMac = OperatingSystem.IsMacOS();
    public static readonly bool IsLinux = OperatingSystem.IsLinux();
    public static readonly bool IsWin = OperatingSystem.IsWindows();

    // errno values
    public const int EPERM = 1, ENOENT = 2, EINTR = 4, EIO = 5, EBADF = 9, EACCES = 13, EEXIST = 17, EINVAL = 22, EPIPE = 32;
    public static readonly int EAGAIN = IsMac ? 35 : 11;
    public static readonly int EINPROGRESS = IsMac ? 36 : 115;
    public static readonly int EADDRINUSE = IsMac ? 48 : 98;
    public static readonly int ECONNREFUSED = IsMac ? 61 : 111;
    public static readonly int ENAMETOOLONG = IsMac ? 63 : 36;
    public static readonly int ENOTDIR = 20;

    // open flags
    public const int O_RDONLY = 0, O_WRONLY = 1, O_RDWR = 2;
    public static readonly int O_CREAT = IsMac ? 0x200 : 0x40;
    public static readonly int O_TRUNC = IsMac ? 0x400 : 0x200;
    public static readonly int O_EXCL = IsMac ? 0x800 : 0x80;
    public static readonly int O_APPEND = IsMac ? 0x8 : 0x400;
    public static readonly int O_NONBLOCK = IsMac ? 0x4 : 0x800;
    public static readonly int O_CLOEXEC = IsMac ? 0x1000000 : 0x80000;
    // O_DIRECTORY and O_NOFOLLOW differ between Linux architectures: x86-64 has
    // 0x10000/0x20000, arm64 (asm-generic) 0x4000/0x8000; 0x10000 there is O_DIRECT
    static readonly bool LinuxArm64 = !IsMac && RuntimeInformation.ProcessArchitecture == Architecture.Arm64;
    public static readonly int O_DIRECTORY = IsMac ? 0x100000 : LinuxArm64 ? 0x4000 : 0x10000;
    public static readonly int O_NOFOLLOW = IsMac ? 0x100 : LinuxArm64 ? 0x8000 : 0x20000;

    public const int F_GETFD = 1, F_SETFD = 2, F_GETFL = 3, F_SETFL = 4, FD_CLOEXEC = 1;
    public const int F_FULLFSYNC = 51; // macOS

    public const short POLLIN = 1, POLLPRI = 2, POLLOUT = 4, POLLERR = 8, POLLHUP = 16, POLLNVAL = 32;

    public const int AF_UNIX = 1, AF_INET = 2;
    public static readonly int AF_INET6 = IsMac ? 30 : IsWin ? 23 : 10;
    public const int SOCK_STREAM = 1;
    public static readonly int SOL_SOCKET = IsMac ? 0xffff : 1;
    public static readonly int SO_ERROR = IsMac ? 0x1007 : 4;
    public static readonly int SO_REUSEADDR = IsMac ? 0x4 : 2;
    public static readonly int SO_RCVBUF = IsMac ? 0x1002 : 8;
    public static readonly int SO_SNDBUF = IsMac ? 0x1001 : 7;
    public static readonly int SO_NOSIGPIPE = 0x1022; // macOS only
    public static readonly int MSG_NOSIGNAL = IsMac ? 0 : 0x4000;
    public static readonly int MSG_DONTWAIT = IsMac ? 0x80 : 0x40;
    public const int SHUT_RD = 0, SHUT_WR = 1, SHUT_RDWR = 2;
    public static readonly int SUN_PATH_MAX = IsMac ? 104 : 108;

    public const int SEEK_SET = 0, SEEK_CUR = 1, SEEK_END = 2;
    public const int LOCK_SH = 1, LOCK_EX = 2, LOCK_NB = 4, LOCK_UN = 8;

    public const int SIGHUP = 1, SIGINT = 2, SIGQUIT = 3, SIGKILL = 9, SIGSEGV = 11, SIGPIPE = 13, SIGTERM = 15;
    public static readonly int SIGSTOP = IsMac ? 17 : 19;
    public static readonly int SIGTSTP = IsMac ? 18 : 20;
    public static readonly int SIGCONT = IsMac ? 19 : 18;
    public static readonly int SIGCHLD = IsMac ? 20 : 17;
    public const int SIGWINCH = 28;

    public static readonly int CLOCK_REALTIME = 0;
    public static readonly int CLOCK_MONOTONIC = IsMac ? 6 : 1;
    public static readonly int CLOCK_THREAD_CPUTIME_ID = IsMac ? 16 : 3;
    public static readonly int CLOCK_PROCESS_CPUTIME_ID = IsMac ? 12 : 2;

    public static readonly ulong TIOCGWINSZ = IsMac ? 0x40087468UL : 0x5413UL;

    [LibraryImport(L, SetLastError = true, EntryPoint = "read")] private static partial nint read_unix(int fd, byte* buf, nint n);
    [LibraryImport(L, SetLastError = true, EntryPoint = "write")] private static partial nint write_unix(int fd, byte* buf, nint n);
    [LibraryImport(L, SetLastError = true, EntryPoint = "pread")] private static partial nint pread_unix(int fd, byte* buf, nint n, long off);
    [LibraryImport(L, SetLastError = true, EntryPoint = "pwrite")] private static partial nint pwrite_unix(int fd, byte* buf, nint n, long off);
    [LibraryImport(L, SetLastError = true, EntryPoint = "close")] private static partial int close_unix(int fd);
    // open, fcntl and ioctl are variadic. On Apple arm64 variadic arguments
    // go on the stack, not in registers, so a plain P/Invoke passes garbage
    // as the mode / argument. The *_va9 imports pad the six remaining
    // argument registers so that the real argument is the 9th, i.e. the
    // first stack slot, which is where the callee's va_arg looks.
    [LibraryImport(L, SetLastError = true, EntryPoint = "open")] private static partial int open_reg(byte* path, int flags, int mode);
    [LibraryImport(L, SetLastError = true, EntryPoint = "open")] private static partial int open_va9(byte* path, int flags, nint p2, nint p3, nint p4, nint p5, nint p6, nint p7, nint mode);
    [LibraryImport(L, SetLastError = true, EntryPoint = "fcntl")] private static partial int fcntl_reg(int fd, int cmd, nint arg);
    [LibraryImport(L, SetLastError = true, EntryPoint = "fcntl")] private static partial int fcntl_va9(int fd, int cmd, nint p2, nint p3, nint p4, nint p5, nint p6, nint p7, nint arg);
    [LibraryImport(L, SetLastError = true, EntryPoint = "ioctl")] private static partial int ioctl_reg(int fd, ulong req, void* arg);
    [LibraryImport(L, SetLastError = true, EntryPoint = "ioctl")] private static partial int ioctl_va9(int fd, ulong req, nint p2, nint p3, nint p4, nint p5, nint p6, nint p7, void* arg);

    /// True where variadic arguments are passed on the stack (Apple arm64).
    public static readonly bool VaOnStack = IsMac && RuntimeInformation.ProcessArchitecture == Architecture.Arm64;

    public static nint read(int fd, byte* buf, nint n) => IsWin ? WinFd.Read(fd, buf, n) : read_unix(fd, buf, n);
    public static nint write(int fd, byte* buf, nint n) => IsWin ? WinFd.Write(fd, buf, n) : write_unix(fd, buf, n);
    public static nint pread(int fd, byte* buf, nint n, long off) => IsWin ? WinFd.Pread(fd, buf, n, off) : pread_unix(fd, buf, n, off);
    public static nint pwrite(int fd, byte* buf, nint n, long off) => IsWin ? WinFd.Pwrite(fd, buf, n, off) : pwrite_unix(fd, buf, n, off);
    public static int close(int fd) => IsWin ? WinFd.Close(fd) : close_unix(fd);
    public static int open(byte* path, int flags, int mode) => IsWin ? WinFd.Open(path, flags, mode) : (VaOnStack ? open_va9(path, flags, 0, 0, 0, 0, 0, 0, mode) : open_reg(path, flags, mode));
    public static int fcntl(int fd, int cmd, int arg) => IsWin ? WinFd.Fcntl(fd, cmd, arg) : (VaOnStack ? fcntl_va9(fd, cmd, 0, 0, 0, 0, 0, 0, arg) : fcntl_reg(fd, cmd, arg));
    public static int ioctl(int fd, ulong req, void* arg) => IsWin ? -1 : (VaOnStack ? ioctl_va9(fd, req, 0, 0, 0, 0, 0, 0, arg) : ioctl_reg(fd, req, arg));

    [LibraryImport(L, SetLastError = true, EntryPoint = "lseek")] private static partial long lseek_unix(int fd, long off, int whence);
    [LibraryImport(L, SetLastError = true, EntryPoint = "fsync")] private static partial int fsync_unix(int fd);
    [LibraryImport(L, SetLastError = true, EntryPoint = "ftruncate")] private static partial int ftruncate_unix(int fd, long len);
    [LibraryImport(L, SetLastError = true, EntryPoint = "flock")] private static partial int flock_unix(int fd, int op);
    [LibraryImport(L, SetLastError = true, EntryPoint = "poll")] private static partial int poll_unix(PollFd* fds, nuint n, int timeout);
    [LibraryImport(L, SetLastError = true, EntryPoint = "pipe")] private static partial int pipe_unix(int* fds);
    [LibraryImport(L, SetLastError = true, EntryPoint = "socket")] private static partial int socket_unix(int domain, int type, int proto);
    [LibraryImport(L, SetLastError = true, EntryPoint = "socketpair")] private static partial int socketpair_unix(int domain, int type, int proto, int* fds);
    [LibraryImport(L, SetLastError = true, EntryPoint = "connect")] private static partial int connect_unix(int fd, byte* addr, uint len);
    [LibraryImport(L, SetLastError = true, EntryPoint = "bind")] private static partial int bind_unix(int fd, byte* addr, uint len);
    [LibraryImport(L, SetLastError = true, EntryPoint = "listen")] private static partial int listen_unix(int fd, int backlog);
    [LibraryImport(L, SetLastError = true, EntryPoint = "accept")] private static partial int accept_unix(int fd, byte* addr, uint* len);
    [LibraryImport(L, SetLastError = true, EntryPoint = "shutdown")] private static partial int shutdown_unix(int fd, int how);
    [LibraryImport(L, SetLastError = true, EntryPoint = "getsockopt")] private static partial int getsockopt_unix(int fd, int level, int name, void* val, uint* len);
    [LibraryImport(L, SetLastError = true, EntryPoint = "setsockopt")] private static partial int setsockopt_unix(int fd, int level, int name, void* val, uint len);
    [LibraryImport(L, SetLastError = true, EntryPoint = "getsockname")] private static partial int getsockname_unix(int fd, byte* addr, uint* len);
    [LibraryImport(L, SetLastError = true, EntryPoint = "send")] private static partial nint send_unix(int fd, byte* buf, nint n, int flags);
    [LibraryImport(L, SetLastError = true, EntryPoint = "recv")] private static partial nint recv_unix(int fd, byte* buf, nint n, int flags);
    [LibraryImport(L, SetLastError = true)] public static partial int unlink(byte* path);
    [LibraryImport(L, SetLastError = true)] public static partial int rename(byte* from, byte* to);
    [LibraryImport(L, SetLastError = true)] public static partial int mkdir(byte* path, int mode);
    [LibraryImport(L, SetLastError = true)] public static partial int rmdir(byte* path);
    [LibraryImport(L, SetLastError = true)] public static partial int access(byte* path, int mode);
    [LibraryImport(L, SetLastError = true)] public static partial int chmod(byte* path, int mode);
    [LibraryImport(L, EntryPoint = "getpid")] private static partial int getpid_unix();
    [LibraryImport(L, EntryPoint = "getuid")] private static partial uint getuid_unix();
    [LibraryImport(L, SetLastError = true)] public static partial int kill(int pid, int sig);
    [LibraryImport(L)] public static partial int raise(int sig);
    [LibraryImport(L, EntryPoint = "isatty")] private static partial int isatty_unix(int fd);
    [LibraryImport(L, SetLastError = true)] public static partial int tcgetattr(int fd, byte* t);
    [LibraryImport(L, SetLastError = true)] public static partial int tcsetattr(int fd, int act, byte* t);
    [LibraryImport(L)] public static partial void cfmakeraw(byte* t);
    [LibraryImport(L, SetLastError = true)] public static partial int gethostname(byte* buf, nuint len);
    [LibraryImport(L, SetLastError = true)] public static partial int getifaddrs(nint* head);
    [LibraryImport(L)] public static partial void freeifaddrs(nint head);
    [LibraryImport(L)] public static partial nint localtime_r(long* t, byte* tm);
    [LibraryImport(L)] public static partial long mktime(byte* tm);
    [LibraryImport(L)] public static partial int clock_gettime(int clk, Timespec* ts);
    [LibraryImport(L)] public static partial nint getenv(byte* name);
    [LibraryImport(L, SetLastError = true)] public static partial int getrlimit(int res, ulong* rl);
    [LibraryImport(L, SetLastError = true)] public static partial int setrlimit(int res, ulong* rl);
    [LibraryImport(L, SetLastError = true)] public static partial int getrusage(int who, byte* ru);
    [LibraryImport(L, SetLastError = true)] public static partial int sysconf(int name);
    [LibraryImport(L)] public static partial nint strerror(int e);

    public static long lseek(int fd, long off, int whence) => IsWin ? WinFd.Lseek(fd, off, whence) : lseek_unix(fd, off, whence);
    public static int fsync(int fd) => IsWin ? WinFd.Fsync(fd) : fsync_unix(fd);
    public static int ftruncate(int fd, long len) => IsWin ? WinFd.Ftruncate(fd, len) : ftruncate_unix(fd, len);
    public static int flock(int fd, int op) => IsWin ? WinFd.Flock(fd, op) : flock_unix(fd, op);
    public static int poll(PollFd* fds, nuint n, int timeout) => IsWin ? WinFd.Poll(fds, n, timeout) : poll_unix(fds, n, timeout);
    public static int pipe(int* fds) => IsWin ? WinFd.Pipe(fds) : pipe_unix(fds);
    public static int socket(int domain, int type, int proto) => IsWin ? WinFd.SocketCreate(domain, type, proto) : socket_unix(domain, type, proto);
    public static int socketpair(int domain, int type, int proto, int* fds) => IsWin ? WinFd.SocketPair(fds) : socketpair_unix(domain, type, proto, fds);
    public static int connect(int fd, byte* addr, uint len) => IsWin ? WinFd.Connect(fd, addr, len) : connect_unix(fd, addr, len);
    public static int bind(int fd, byte* addr, uint len) => IsWin ? WinFd.Bind(fd, addr, len) : bind_unix(fd, addr, len);
    public static int listen(int fd, int backlog) => IsWin ? WinFd.Listen(fd, backlog) : listen_unix(fd, backlog);
    public static int accept(int fd, byte* addr, uint* len) => IsWin ? WinFd.Accept(fd) : accept_unix(fd, addr, len);
    public static int shutdown(int fd, int how) => IsWin ? WinFd.Shutdown(fd, how) : shutdown_unix(fd, how);
    public static int getsockopt(int fd, int level, int name, void* val, uint* len) => IsWin ? WinFd.GetSockOpt(fd, level, name, val, len) : getsockopt_unix(fd, level, name, val, len);
    public static int setsockopt(int fd, int level, int name, void* val, uint len) => IsWin ? WinFd.SetSockOpt(fd, level, name, val, len) : setsockopt_unix(fd, level, name, val, len);
    public static int getsockname(int fd, byte* addr, uint* len) => IsWin ? WinFd.GetSockName(fd, addr, len) : getsockname_unix(fd, addr, len);
    public static nint send(int fd, byte* buf, nint n, int flags) => IsWin ? WinFd.Write(fd, buf, n) : send_unix(fd, buf, n, flags);
    public static nint recv(int fd, byte* buf, nint n, int flags) => IsWin ? WinFd.Read(fd, buf, n) : recv_unix(fd, buf, n, flags);
    public static int getpid() => IsWin ? Environment.ProcessId : getpid_unix();
    public static uint getuid() => IsWin ? 0u : getuid_unix();
    public static int isatty(int fd) => IsWin ? (Win.Console.IsTty(fd) ? 1 : 0) : isatty_unix(fd);

    public static int Errno => IsWin ? WinFd.LastErrno : Marshal.GetLastPInvokeError();

    /// NUL-terminated copy of a byte string for a path argument.
    public static byte[] Z(string s)
    {
        var b = new byte[s.Length + 1];
        for (int i = 0; i < s.Length; i++) b[i] = (byte)s[i];
        return b;
    }

    public static long ClockNs(int clk)
    {
        if (IsWin)
        {
            if (clk == CLOCK_MONOTONIC) return (long)Win.MonoNs();
            if (clk == CLOCK_THREAD_CPUTIME_ID) return (long)Win.ThreadCpuNs();
            return (DateTime.UtcNow - DateTime.UnixEpoch).Ticks * 100L;
        }
        Timespec ts;
        clock_gettime(clk, &ts);
        return unchecked(ts.sec * 1_000_000_000L + ts.nsec);
    }
}
