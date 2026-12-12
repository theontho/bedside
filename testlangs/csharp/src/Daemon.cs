// daemon.zig: `vitals daemon`: sample every interval, append to the store,
// serve the read-only API on a Unix socket and optional TCP listeners. One
// thread and one poll loop over raw fds, as in Zig.
using System;
using System.Buffers.Binary;
using System.Collections.Generic;
using System.Net;
using System.Runtime.InteropServices;

namespace Vitals;

public static unsafe class Daemon
{
    public const string VersionString = "0.1.0";

    static volatile bool stopFlag;
    static readonly List<PosixSignalRegistration> sigs = new();

    public static void InstallSignals()
    {
        foreach (var s in new[] { PosixSignal.SIGTERM, PosixSignal.SIGINT })
        {
            sigs.Add(PosixSignalRegistration.Create(s, ctx =>
            {
                ctx.Cancel = true;
                stopFlag = true;
            }));
        }
    }

    public static bool Stopping() => stopFlag;

    public sealed class Client
    {
        public int Fd;
        public byte[] In = new byte[256];
        public int InLen;
        public Codec.Buf Out = new(256);
        /// bytes of Out already written to the socket
        public int OutPos;
        public bool Subscribed;
        public uint DirGen = uint.MaxValue;
        public bool Tcp;
        public bool Dead;
        /// last accept, complete request or successful write (monotonic ns)
        public ulong ActiveNs;

        public long Pending() => Out.Len - OutPos;
    }

    public const int MaxClients = 64;
    public const int MaxOut = 8 << 20;
    public const long MaxOutHard = MaxOut + Proto.MaxFrame + (1 << 20);
    public const int MaxReq = 1 << 20;
    public const ulong IdleNs = 30UL * 1_000_000_000;

    public struct Frame
    {
        public byte Ty;
        public int Off, Len; // payload in client In
        public int Size;
    }

    public sealed class Server : IDisposable
    {
        public List<int> Listeners = new();
        public List<bool> TcpListeners = new();
        public List<Client> Clients = new();
        public string SocketPath = "";

        public void ListenUnix(string path)
        {
            if (Sys.IsWindows)
            {
                var l = WinPipeListener.Bind(path);
                int wfd = WinFd.WrapPipeListener(l);
                AddListener(wfd, false);
                return;
            }
            int probe = -1;
            try { probe = Proto.Connect(path); } catch (ZErr) { }
            if (probe >= 0)
            {
                Sys.Close(probe);
                throw new ZErr("AlreadyRunning");
            }
            if (path.Length + 1 > 512) throw new ZErr("NameTooLong");
            Sys.Unlink(path);
            int slash = path.LastIndexOf('/');
            if (slash >= 0) Sys.Mkdirp(path.Substring(0, slash));
            var sa = Proto.UnixAddr(path);
            int fd = Libc.socket(Libc.AF_UNIX, Libc.SOCK_STREAM, 0);
            if (fd < 0) throw new ZErr("Socket");
            try
            {
                fixed (byte* p = sa)
                    if (Libc.bind(fd, p, (uint)sa.Length) != 0) throw new ZErr("Bind");
                var z = Libc.Z(path);
                fixed (byte* p = z) Libc.chmod(p, 0x180);
                if (Libc.listen(fd, 16) != 0) throw new ZErr("Listen");
            }
            catch
            {
                Sys.Close(fd);
                throw;
            }
            AddListener(fd, false);
            SocketPath = path;
        }

        public void ListenTcp(string addr)
        {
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
            // getaddrinfo with AI_PASSIVE | AI_NUMERICHOST: numeric hosts only; "" is any
            IPAddress ip;
            if (host.Length == 0) ip = IPAddress.Any;
            else if (!IPAddress.TryParse(B.Real(host), out ip!)) throw new ZErr("Resolve");
            if (B.ParseU16(port) is not ushort p) throw new ZErr("Resolve");
            var sa = Proto.SockAddr(ip, p);
            int fam = ip.AddressFamily == System.Net.Sockets.AddressFamily.InterNetworkV6 ? Libc.AF_INET6 : Libc.AF_INET;
            int fd = Libc.socket(fam, Libc.SOCK_STREAM, 0);
            if (fd < 0) throw new ZErr("Socket");
            try
            {
                int one = 1;
                Libc.setsockopt(fd, Libc.SOL_SOCKET, Libc.SO_REUSEADDR, &one, 4);
                fixed (byte* sp = sa)
                    if (Libc.bind(fd, sp, (uint)sa.Length) != 0) throw new ZErr("Bind");
                if (Libc.listen(fd, 16) != 0) throw new ZErr("Listen");
            }
            catch
            {
                Sys.Close(fd);
                throw;
            }
            AddListener(fd, true);
        }

        void AddListener(int fd, bool tcp)
        {
            Libc.fcntl(fd, Libc.F_SETFD, Libc.FD_CLOEXEC);
            SetNonblock(fd);
            Listeners.Add(fd);
            TcpListeners.Add(tcp);
        }

        public void Dispose()
        {
            foreach (int fd in Listeners) Sys.Close(fd);
            foreach (var cl in Clients) FreeClient(cl);
            Listeners.Clear();
            TcpListeners.Clear();
            Clients.Clear();
            if (SocketPath.Length > 0 && SocketPath.Length < 511) Sys.Unlink(SocketPath);
        }

        static void FreeClient(Client cl) => Sys.Close(cl.Fd);

        public void Accept(int lfd, bool tcp)
        {
            while (true)
            {
                int fd = Libc.accept(lfd, null, null);
                if (fd < 0) return;
                try { AddClient(fd, tcp, Sys.MonoNs()); } catch (ZErr) { }
            }
        }

        /// Serve a new connection; when all slots are taken the longest-idle
        /// unsubscribed client makes room, else the new one is closed (Full).
        public void AddClient(int fd, bool tcp, ulong now)
        {
            Reap();
            if (Clients.Count >= MaxClients)
            {
                int? victim = OldestIdle();
                if (victim == null)
                {
                    Sys.Close(fd);
                    throw new ZErr("Full");
                }
                var cl0 = Clients[victim.Value];
                SwapRemove(Clients, victim.Value);
                FreeClient(cl0);
            }
            Libc.fcntl(fd, Libc.F_SETFD, Libc.FD_CLOEXEC);
            SetNonblock(fd);
            Proto.NoSigpipe(fd);
            Clients.Add(new Client { Fd = fd, Tcp = tcp, ActiveNs = now });
        }

        int? OldestIdle()
        {
            int? best = null;
            for (int i = 0; i < Clients.Count; i++)
            {
                var cl = Clients[i];
                if (cl.Subscribed) continue;
                if (best == null || cl.ActiveNs < Clients[best.Value].ActiveNs) best = i;
            }
            return best;
        }

        public void SweepIdle(ulong now)
        {
            foreach (var cl in Clients)
                if (!cl.Subscribed && Z.SatSubU(now, cl.ActiveNs) >= IdleNs) cl.Dead = true;
        }

        public static void FlushClient(Client cl)
        {
            fixed (byte* p = cl.Out.Data)
            {
                while (cl.Pending() > 0)
                {
                    nint n = Libc.write(cl.Fd, p + cl.OutPos, (nint)cl.Pending());
                    if (n < 0)
                    {
                        int e = Libc.Errno;
                        if (e == Libc.EAGAIN || e == Libc.EINTR) break;
                        cl.Dead = true;
                        return;
                    }
                    if (n > 0) cl.ActiveNs = Sys.MonoNs();
                    cl.OutPos += (int)n;
                }
            }
            if (cl.OutPos == cl.Out.Len)
            {
                cl.Out.Clear();
                cl.OutPos = 0;
            }
            else if (cl.OutPos >= 1 << 20)
            {
                cl.Out.Consume(cl.OutPos);
                cl.OutPos = 0;
            }
            if (cl.Pending() > MaxOutHard) cl.Dead = true;
        }

        static readonly byte[] rbuf = new byte[16384];

        /// Read what the socket has, keeping at most one full request frame
        /// buffered beyond what has been answered.
        public void ReadInput(Client cl)
        {
            while (cl.Pending() <= MaxOut && cl.InLen < 4 + MaxReq)
            {
                int room = Math.Min(rbuf.Length, 4 + MaxReq - cl.InLen);
                nint n;
                fixed (byte* p = rbuf) n = Libc.read(cl.Fd, p, room);
                if (n == 0)
                {
                    cl.Dead = true;
                    return;
                }
                if (n < 0)
                {
                    int e = Libc.Errno;
                    if (e == Libc.EAGAIN || e == Libc.EINTR) break;
                    cl.Dead = true;
                    return;
                }
                if (cl.In.Length - cl.InLen < n) Array.Resize(ref cl.In, Math.Max(cl.In.Length * 2, cl.InLen + (int)n));
                Buffer.BlockCopy(rbuf, 0, cl.In, cl.InLen, (int)n);
                cl.InLen += (int)n;
                if (cl.InLen >= 4)
                {
                    uint len = BinaryPrimitives.ReadUInt32LittleEndian(cl.In);
                    if (len == 0 || len > MaxReq)
                    {
                        cl.Dead = true;
                        return;
                    }
                    if (cl.InLen >= 4 + len) break;
                }
            }
        }

        /// The next complete request, if the client may be answered now.
        public static Frame? NextFrame(Client cl)
        {
            if (cl.Dead || cl.Pending() > MaxOut || cl.InLen < 4) return null;
            uint len = BinaryPrimitives.ReadUInt32LittleEndian(cl.In);
            if (len == 0 || len > MaxReq)
            {
                cl.Dead = true;
                return null;
            }
            if (cl.InLen < 4 + len) return null;
            return new Frame { Ty = cl.In[4], Off = 5, Len = (int)len - 1, Size = 4 + (int)len };
        }

        public static void Consume(Client cl, Frame f)
        {
            int rest = cl.InLen - f.Size;
            Buffer.BlockCopy(cl.In, f.Size, cl.In, 0, rest);
            cl.InLen = rest;
            // a buffer grown for a 1 MiB request need not stay that big
            if (rest == 0 && cl.In.Length > 65536) cl.In = new byte[256];
            cl.ActiveNs = Sys.MonoNs();
        }

        public void Reap()
        {
            int i = 0;
            while (i < Clients.Count)
            {
                var cl = Clients[i];
                if (cl.Dead)
                {
                    SwapRemove(Clients, i);
                    FreeClient(cl);
                }
                else i++;
            }
        }
    }

    static void SwapRemove<T>(List<T> l, int i)
    {
        int last = l.Count - 1;
        l[i] = l[last];
        l.RemoveAt(last);
    }

    public static void SetNonblock(int fd)
    {
        int fl = Libc.fcntl(fd, Libc.F_GETFL, 0);
        Libc.fcntl(fd, Libc.F_SETFL, fl | Libc.O_NONBLOCK);
    }

    public sealed class DaemonT : IDisposable
    {
        public Config Cfg;
        public Series.Registry Reg = new();
        public Db Db;
        public Collector Col;
        public Series.Sample Sample = new();
        public Server Server = new();
        public Codec.Buf Info = new(1024);
        public Vitals.Jobs.Tracker? Jobs;
        public Plug? Plug;
        public string Host;
        public int LockFd = -1;
        public ulong LastInfoNs;
        public ulong Ticks;
        public ulong SampleNsTotal;
        public List<string> PendingListen = new();
        public ulong LastListenTryNs;
        public Vitals.Procs.Scanner Procs = new();
        public ulong ProcsUntilNs;
        public Vitals.Procs.PowerMean ProcsW = new();

        public DaemonT(Config cfg)
        {
            Cfg = cfg;
            Host = Sys.Hostname();
            Sys.Mkdirp(cfg.DataDir);
            string lockPath = cfg.DataDir + "/lock";
            if (lockPath.Length >= 1024) throw new ZErr("NameTooLong");
            LockFd = Sys.OpenFlags(lockPath, Libc.O_RDWR | Libc.O_CREAT, 0x180);
            if (Libc.flock(LockFd, Libc.LOCK_EX | Libc.LOCK_NB) != 0)
            {
                Sys.Close(LockFd);
                LockFd = -1;
                throw new ZErr("AlreadyRunning");
            }
            Db = new Db(cfg.DataDir, cfg.Tiers, Reg);
            Db.SyncEveryNs = (ulong)cfg.FsyncSeconds * 1_000_000_000UL;
            Col = Collector.Create(Reg);
            if (cfg.Plug.Url.Length > 0)
            {
                try { Plug = new Plug(cfg.Plug, Reg); } catch (ZErr) { Plug = null; }
            }
            if (cfg.Jobs) Jobs = new Vitals.Jobs.Tracker(cfg, Col);
        }

        public void Dispose()
        {
            Db.Close();
            Jobs?.Dispose();
            Plug?.Dispose();
            Server.Dispose();
            Col.Dispose();
            Db.Dispose();
            Procs.Dispose();
            if (LockFd >= 0) Sys.Close(LockFd);
            LockFd = -1;
        }

        void BuildInfo()
        {
            Info.Clear();
            Info.Text($"host={Host}\nversion={VersionString}\nproto={Proto.Version}\ninterval={Cfg.Interval}\nsource=daemon\n");
            Col.Info(Info);
            if (Cfg.PricePerKwh is double p) Info.Text($"price_per_kwh={Z.D(p)}\ncurrency={Cfg.Currency}\n");
            Info.Text($"baseline_watts={Z.D(Cfg.BaselineWatts)}\npsu_efficiency={Z.D(Cfg.PsuEfficiency)}\n");
            Info.Text(Jobs != null ? "jobs=1\n" : "jobs=0\n");
            Info.Text($"procs={Procs.KeysText()}\n");
        }

        public void Run()
        {
            long now = Sys.Now();
            Db.Recover(now);
            try { Server.ListenUnix(Cfg.Socket); }
            catch (ZErr e)
            {
                Sys.Eprint($"vitals: cannot listen on {Cfg.Socket}: {e.Name}\n");
                if (e.Name == "AlreadyRunning") throw;
            }
            foreach (var addr in Cfg.Listen)
            {
                try { Server.ListenTcp(addr); }
                catch (ZErr e)
                {
                    Sys.Eprint($"vitals: cannot listen on {addr}: {e.Name}; retrying every 30 s\n");
                    PendingListen.Add(addr);
                }
            }
            LastListenTryNs = Sys.MonoNs();
            Sample.Reset(Reg.Count(), now);
            Col.Sample(Sample);
            BuildInfo();
            LastInfoNs = Sys.MonoNs();
            long iv = Cfg.Interval;
            Int128 ivNs = (Int128)iv * 1_000_000_000;
            Int128 nextNs = Z.DivFloor(Sys.NowNs(), ivNs) * ivNs + ivNs;
            var pfds = new PollFd[16];
            while (!Stopping())
            {
                Int128 waitNs = nextNs - Sys.NowNs();
                if (waitNs <= 0)
                {
                    long t = (long)Z.DivFloor(nextNs, 1_000_000_000);
                    try { Tick(t); }
                    catch (ZErr e) { Sys.Eprint($"vitals: tick failed: {e.Name}\n"); }
                    nextNs += ivNs;
                    Int128 behind = Sys.NowNs() - nextNs;
                    if (behind > 0) nextNs += Z.DivFloor(behind, ivNs) * ivNs + ivNs;
                    continue;
                }
                int nl = Server.Listeners.Count;
                int total = nl + Server.Clients.Count;
                if (pfds.Length < total) pfds = new PollFd[Math.Max(total, pfds.Length * 2)];
                int k = 0;
                foreach (int fd in Server.Listeners) pfds[k++] = new PollFd { fd = fd, events = Libc.POLLIN };
                foreach (var cl in Server.Clients)
                {
                    short ev = cl.Pending() > MaxOut ? (short)0 : Libc.POLLIN;
                    if (cl.Pending() > 0) ev |= Libc.POLLOUT;
                    pfds[k++] = new PollFd { fd = cl.Fd, events = ev };
                }
                int ms = (int)Int128.Min(Z.DivFloor(waitNs, 1_000_000) + 1, 1000);
                int n;
                fixed (PollFd* pp = pfds) n = Libc.poll(pp, (nuint)total, ms);
                Server.SweepIdle(Sys.MonoNs());
                if (n <= 0)
                {
                    Server.Reap();
                    continue;
                }
                int ncl = total - nl;
                for (int i = 0; i < ncl; i++)
                {
                    var p = pfds[nl + i];
                    var cl = Server.Clients[i];
                    if ((p.revents & (Libc.POLLIN | Libc.POLLHUP | Libc.POLLERR)) != 0) ReadClient(cl);
                    if ((p.revents & Libc.POLLOUT) != 0)
                    {
                        Server.FlushClient(cl);
                        Answer(cl);
                    }
                    if ((p.revents & (Libc.POLLHUP | Libc.POLLERR)) != 0 && cl.Pending() > MaxOut) cl.Dead = true;
                }
                Server.Reap();
                for (int i = 0; i < nl; i++)
                {
                    if ((pfds[i].revents & Libc.POLLIN) != 0) Server.Accept(pfds[i].fd, Server.TcpListeners[i]);
                }
            }
            Db.Sync();
        }

        void RetryListeners()
        {
            int i = 0;
            while (i < PendingListen.Count)
            {
                string addr = PendingListen[i];
                try
                {
                    Server.ListenTcp(addr);
                    Sys.Eprint($"vitals: now listening on {addr}\n");
                    SwapRemove(PendingListen, i);
                }
                catch (ZErr) { i++; }
            }
        }

        void Tick(long t)
        {
            ulong t0 = Sys.MonoNs();
            Sample.Reset(Reg.Count(), t);
            Col.Sample(Sample);
            Plug?.Sample(Sample);
            if (Jobs != null)
            {
                try { Jobs.Tick(t, Col); }
                catch (ZErr e) { Sys.Eprint($"vitals: jobs: {e.Name}\n"); }
            }
            if (Sys.MonoNs() < ProcsUntilNs)
            {
                ProcsW.Add(CpuWatts());
                if (Procs.Due(Sys.MonoNs(), 100UL * 1_000_000)) Procs.Scan(Sys.MonoNs(), ProcsW.Take(CpuWatts()));
            }
            if (Sys.MonoNs() >= ProcsUntilNs && Procs.LastNs != 0)
            {
                Procs.Reset();
                ProcsW = new Vitals.Procs.PowerMean();
            }
            Db.Append(t, Sample.Items);
            SampleNsTotal += Sys.MonoNs() - t0;
            Ticks++;
            if (PendingListen.Count > 0 && Sys.MonoNs() - LastListenTryNs >= 30UL * 1_000_000_000)
            {
                LastListenTryNs = Sys.MonoNs();
                RetryListeners();
            }
            if (Sys.MonoNs() - LastInfoNs > 60UL * 1_000_000_000)
            {
                try { BuildInfo(); } catch (ZErr) { }
                LastInfoNs = Sys.MonoNs();
            }
            foreach (var cl in Server.Clients)
            {
                if (!cl.Subscribed || cl.Dead) continue;
                if (cl.Pending() > MaxOut)
                {
                    cl.Dead = true;
                    continue;
                }
                if (cl.DirGen != Reg.Generation)
                {
                    WriteDirectory(cl.Out);
                    cl.DirGen = Reg.Generation;
                }
                WriteLive(cl.Out);
                Server.FlushClient(cl);
            }
            Server.Reap();
        }

        /// CPU package power for the Linux per-process energy estimate.
        double? CpuWatts()
        {
            foreach (var name in new[] { "p.pkg", "p.apu.cpu" })
            {
                if (Reg.Find(name) is not uint id) continue;
                long v = Sample.Get(id);
                if (v == Codec.MISSING) continue;
                return (double)v / (double)Reg.Get(id).Scale;
            }
            return null;
        }

        void AnswerProcs(Client cl, byte[] data, int off, int len)
        {
            var r = new Codec.Reader(data, off, len);
            byte kraw;
            try { kraw = r.Byte(); } catch (ZErr) { kraw = 0; }
            ushort n;
            try { n = r.U16(); } catch (ZErr) { n = 20; }
            var key = (Vitals.Procs.Key)kraw;
            if (kraw >= Vitals.Procs.KeyNames.Length || !Procs.Keys()[kraw]) key = Vitals.Procs.Key.Cpu;
            ulong now = Sys.MonoNs();
            if (key == Vitals.Procs.Key.Net) Procs.WantNet(now);
            if (now >= ProcsUntilNs || Procs.LastNs == 0)
            {
                Procs.Reset();
                ProcsW = new Vitals.Procs.PowerMean();
                Procs.Scan(now, CpuWatts());
            }
            else if (Procs.Due(now, 0))
            {
                Procs.Scan(now, ProcsW.Take(CpuWatts()));
            }
            ProcsUntilNs = Sys.MonoNs() + 10UL * 1_000_000_000;
            bool args = Cfg.ProcArgs == "all" ? true : Cfg.ProcArgs == "none" ? false : !cl.Tcp;
            int at = Proto.Begin(cl.Out, Proto.Resp.Procs);
            Procs.Write(cl.Out, new Vitals.Procs.Opts { Key = key, N = Math.Max(n, (ushort)1), Args = args });
            Proto.End(cl.Out, at);
        }

        void WriteDirectory(Codec.Buf b)
        {
            int at = Proto.Begin(b, Proto.Resp.Directory);
            b.U32(Reg.Generation);
            b.U16(checked((ushort)Reg.Count()));
            foreach (var s in Reg.List)
            {
                Proto.Str16(b, s.Name);
                b.U32(s.Scale);
            }
            Proto.End(b, at);
        }

        void WriteLive(Codec.Buf b)
        {
            int at = Proto.Begin(b, Proto.Resp.Live);
            b.I64(Sample.T);
            var vals = Sample.Items;
            b.U16(checked((ushort)vals.Length));
            foreach (long v in vals) b.I32(v == Codec.MISSING ? Proto.NONE : Proto.Clamp32(v));
            Proto.End(b, at);
        }

        void ReadClient(Client cl)
        {
            while (!cl.Dead)
            {
                int before = cl.InLen;
                Server.ReadInput(cl);
                Answer(cl);
                if (cl.InLen == before || cl.Pending() > MaxOut) break;
            }
        }

        /// Answer buffered requests while the client's unread output allows.
        void Answer(Client cl)
        {
            while (Server.NextFrame(cl) is Frame f)
            {
                try { Handle(cl, f.Ty, cl.In, f.Off, f.Len); }
                catch (ZErr e) { SendError(cl, e.Name); }
                catch (OverflowException) { SendError(cl, "Overflow"); }
                Server.Consume(cl, f);
            }
            Server.FlushClient(cl);
        }

        static void SendError(Client cl, string msg)
        {
            int at = Proto.Begin(cl.Out, Proto.Resp.Err);
            cl.Out.Text(msg);
            Proto.End(cl.Out, at);
        }

        void Handle(Client cl, byte ty, byte[] data, int off, int len)
        {
            switch ((Proto.Req)ty)
            {
                case Proto.Req.Info:
                    {
                        int at = Proto.Begin(cl.Out, Proto.Resp.Info);
                        cl.Out.Bytes(Info.RO());
                        Proto.End(cl.Out, at);
                        break;
                    }
                case Proto.Req.Subscribe:
                    cl.Subscribed = true;
                    WriteDirectory(cl.Out);
                    cl.DirGen = Reg.Generation;
                    if (Sample.T != 0) WriteLive(cl.Out);
                    break;
                case Proto.Req.Query:
                    {
                        var r = new Codec.Reader(data, off, len);
                        long start = r.I64();
                        long stop = r.I64();
                        uint step = Math.Max(r.U32(), 1u);
                        ushort n = r.U16();
                        var names = new List<string>(n);
                        for (int i = 0; i < n; i++) names.Add(Proto.ReadStr16(ref r));
                        Proto.CheckQuery(start, stop, step, names);
                        var res = Db.Query(names, start, stop, step);
                        Proto.EncodeResult(cl.Out, res);
                        break;
                    }
                case Proto.Req.Jobs:
                    {
                        var r = new Codec.Reader(data, off, len);
                        long since;
                        try { since = r.I64(); } catch (ZErr) { since = 0; }
                        int at = Proto.Begin(cl.Out, Proto.Resp.Jobs);
                        if (Jobs != null) Jobs.WriteJson(cl.Out, since);
                        else cl.Out.Text("{\"live\":[],\"done\":[]}");
                        Proto.End(cl.Out, at);
                        break;
                    }
                case Proto.Req.JobSeries:
                    {
                        var r = new Codec.Reader(data, off, len);
                        string key = Proto.ReadStr16(ref r);
                        if (Jobs == null) throw new ZErr("NoJobs");
                        var res = Jobs.Series(key);
                        Proto.EncodeResult(cl.Out, res);
                        break;
                    }
                case Proto.Req.Procs:
                    AnswerProcs(cl, data, off, len);
                    break;
                case Proto.Req.Sensors:
                    {
                        int at = Proto.Begin(cl.Out, Proto.Resp.Sensors);
                        cl.Out.Text($"t={Sample.T}\n\n");
                        Col.SensorList(cl.Out, Sample);
                        Proto.End(cl.Out, at);
                        break;
                    }
                default:
                    throw new ZErr("UnknownRequest");
            }
        }
    }

    public static void CheckQuery(long start, long stop, uint step, IReadOnlyList<string> names) => Proto.CheckQuery(start, stop, step, names);

    public static void Main(Config cfg)
    {
        InstallSignals();
        DaemonT d;
        try { d = new DaemonT(cfg); }
        catch (ZErr e)
        {
            if (e.Name == "AlreadyRunning") Sys.Eprint($"vitals: another daemon already uses {cfg.DataDir}\n");
            throw;
        }
        using (d)
        {
            Sys.Eprint($"vitals: daemon on {d.Host}: {d.Reg.Count()} series, data in {cfg.DataDir}, socket {cfg.Socket}\n");
            d.Run();
            Sys.Eprint($"vitals: stopping after {d.Ticks} samples (avg {(d.Ticks > 0 ? d.SampleNsTotal / d.Ticks / 1000 : 0)} us/sample)\n");
        }
    }
}
