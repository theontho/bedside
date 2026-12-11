// fleet.zig: the fleet view: every host in the hosts table at once, one
// btop-style box each. The view keeps its own connections (one per host,
// opened while it is shown, separate from the main single-host connection)
// with the same reconnect backoff as the main view, and a short in-memory
// history per host from live frames. Name lookups run on a thread per
// lookup (Zig: a detached resolver thread), connects are non-blocking and
// polled with the rest of the TUI (poll, never select: fds above 1024 work).
using System;
using System.Collections.Generic;
using System.Net;
using System.Net.Sockets;
using System.Threading;

namespace Vitals;

public sealed unsafe partial class Fleet
{
    /// Hosts the fleet view connects to and shows (more are counted in the
    /// footer); the view scrolls when they do not fit.
    public const int MaxHosts = 256;
    const int MaxGpuRows = 2;
    const int MaxAddrs = 8;

    const ulong NsPerS = 1_000_000_000;
    const ulong NsPerMs = 1_000_000;

    public enum State { Idle, Connecting, Live, Down }

    /// A name lookup on its own thread, so slow DNS never freezes the UI. The
    /// fleet abandons a lookup it no longer wants (the thread's answer is
    /// then dropped).
    internal sealed class Resolve
    {
        public const int Running = 0;
        public const int Done = 1;
        public const int Abandoned = 2;

        int state = Running;
        public int St => Volatile.Read(ref state);
        readonly string host;
        readonly string port;
        public int N;
        public readonly byte[][] Addrs = new byte[MaxAddrs][];
        public readonly int[] Fams = new int[MaxAddrs];

        Resolve(string host, string port)
        {
            this.host = host;
            this.port = port;
        }

        public static Resolve Start(string host, string port)
        {
            var r = new Resolve(host, port);
            try
            {
                var th = new Thread(r.Run) { IsBackground = true, Name = "fleet-resolve" };
                th.Start();
            }
            catch (Exception e) when (e is OutOfMemoryException || e is ThreadStartException)
            {
                // no thread: resolve here (blocking, as before)
                r.Lookup();
                Volatile.Write(ref r.state, Done);
            }
            return r;
        }

        /// getaddrinfo(host, port, SOCK_STREAM) as Proto.Connect resolves.
        void Lookup()
        {
            if (B.ParseU16(port) is not ushort p) return;
            if (host.Length == 0) return; // getaddrinfo("") names no host
            IPAddress[] addrs;
            try
            {
                if (IPAddress.TryParse(B.Real(host), out var ip)) addrs = new[] { ip };
                else addrs = Dns.GetHostAddresses(B.Real(host));
            }
            catch (SocketException) { return; }
            catch (ArgumentException) { return; }
            foreach (var a in addrs)
            {
                if (N == MaxAddrs) break;
                if (a.AddressFamily != AddressFamily.InterNetwork && a.AddressFamily != AddressFamily.InterNetworkV6) continue;
                Addrs[N] = Proto.SockAddr(a, p);
                Fams[N] = a.AddressFamily == AddressFamily.InterNetworkV6 ? Libc.AF_INET6 : Libc.AF_INET;
                N++;
            }
        }

        void Run()
        {
            Lookup();
            Interlocked.CompareExchange(ref state, Done, Running);
        }

        /// The fleet no longer wants the answer.
        public void Abandon() => Interlocked.CompareExchange(ref state, Abandoned, Running);
    }

    public sealed class Host
    {
        public string Name;
        public string Addr;
        /// App host index (the key that opens this host in the main view).
        public int Idx;
        public Proto.Conn? Conn;
        /// name lookup in progress (TCP hosts)
        internal Resolve? Res;
        /// its addresses, tried in order until one connects
        public byte[][] Addrs = new byte[MaxAddrs][];
        public int[] Fams = new int[MaxAddrs];
        public int NAddrs;
        public int AddrI;
        /// non-blocking connect in progress
        public int PendFd = -1;
        public ulong PendUntilNs;
        public State State = State.Idle;
        public Tui.Dir Dir = new();
        public Tui.Info Info = new();
        public bool Have;
        /// a live frame arrived on the current connection (until then a
        /// reconnected host is not "live", whatever it showed before)
        public bool LiveSeen;
        public long LastT;
        public ulong LastFrameNs;
        public ulong ReconnectAtNs;
        public ulong BackoffMs;
        public uint IntervalS = 1;
        /// Same machine as an earlier entry (e.g. "local" and its tailnet
        /// address): hidden and not reconnected.
        public bool Dup;
        /// history asked for since the connection opened
        public bool Prefilled;
        /// ... and received
        public bool Filled;
        public Tui.Hist HCpu = new();
        public Tui.Hist[] HGpu = { new(), new() };
        public Tui.Hist HRam = new();
        public Tui.Hist HWatts = new();
        /// busiest process (daemons with `procs=` in their info), every 5 s
        public string TopName = "";
        public int TopLen;
        public double? TopCpu;
        public ulong TopReqNs;

        public Host(string name, string addr, int idx)
        {
            Name = name;
            Addr = addr;
            Idx = idx;
        }

        internal string Label() => Tui.Masked(1, "host ", Idx + 1, Info.Get("host") ?? Name, 24);
    }

    public Host[] Hosts;
    /// pollfd index -> host index, as filled by Fds()
    readonly int[] fdHost = new int[MaxHosts];
    int fdN;
    public bool Open_;
    /// hosts in the table beyond MaxHosts (named in the footer)
    public int Extra;
    /// first card row shown (wheel, swipe, arrows, PgUp/PgDn, Home/End)
    public int Scroll;
    /// the grid of the last frame (scroll limits, drag step)
    public Grid Grid_ = new();

    public Fleet(IReadOnlyList<Config.Host> hosts)
    {
        int n = Math.Min(hosts.Count, MaxHosts);
        Hosts = new Host[n];
        for (int i = 0; i < n; i++) Hosts[i] = new Host(hosts[i].Name, hosts[i].Addr, i);
        Extra = hosts.Count - n;
    }

    public void Dispose() => Close();

    /// Start connecting to every host (non-blocking).
    public void Open()
    {
        Open_ = true;
        foreach (var h in Hosts)
        {
            h.BackoffMs = 0;
            h.ReconnectAtNs = 0;
            if (h.Conn == null && h.PendFd < 0 && !h.Dup) StartConnect(h);
        }
    }

    /// Close every connection (values and history stay for the next open).
    public void Close()
    {
        Open_ = false;
        foreach (var h in Hosts)
        {
            h.Conn?.Dispose();
            h.Conn = null;
            if (h.PendFd >= 0) Sys.Close(h.PendFd);
            h.PendFd = -1;
            h.Res?.Abandon();
            h.Res = null;
            h.ReconnectAtNs = 0;
            h.State = State.Idle;
        }
    }

    // ------------------------------------------------------------ connections

    void StartConnect(Host h)
    {
        h.State = State.Connecting;
        string addr = h.Addr;
        string path = addr;
        if (B.StartsWith(addr, "unix:")) path = addr.Substring(5);
        if (path.Length > 0 && (path[0] == '/' || path[0] == '.'))
        {
            int fd;
            try { fd = Proto.Connect(addr); }
            catch (ZErr)
            {
                Failed(h);
                return;
            }
            Established(h, fd);
            return;
        }
        string host = addr;
        string port = "7788";
        int colon = addr.LastIndexOf(':');
        if (colon >= 0)
        {
            host = addr.Substring(0, colon);
            port = addr.Substring(colon + 1);
        }
        host = B.Trim(host, "[]");
        // sys.z into 256- and 16-byte buffers
        if (host.Length + 1 > 256 || port.Length + 1 > 16)
        {
            Failed(h);
            return;
        }
        // resolved again on every attempt (addresses change); the answer is
        // picked up by Tick()
        h.Res = Resolve.Start(host, port);
        h.PendUntilNs = Sys.MonoNs() + 10 * NsPerS;
        TakeResolve(h);
    }

    /// A finished lookup: connect to its first address.
    void TakeResolve(Host h)
    {
        var r = h.Res;
        if (r == null) return;
        if (r.St != Resolve.Done) return;
        h.Res = null;
        h.NAddrs = r.N;
        for (int i = 0; i < r.N; i++)
        {
            h.Addrs[i] = r.Addrs[i];
            h.Fams[i] = r.Fams[i];
        }
        h.AddrI = 0;
        ConnectNext(h);
    }

    /// Non-blocking connect to the next address of the lookup; every
    /// address failed: down (retried with backoff).
    internal void ConnectNext(Host h)
    {
        for (; h.AddrI < h.NAddrs; h.AddrI++)
        {
            int i = h.AddrI;
            int fd = Libc.socket(h.Fams[i], Libc.SOCK_STREAM, 0);
            if (fd < 0) continue;
            int fl = Libc.fcntl(fd, Libc.F_GETFL, 0);
            Libc.fcntl(fd, Libc.F_SETFL, fl | Libc.O_NONBLOCK);
            int rc;
            fixed (byte* p = h.Addrs[i]) rc = Libc.connect(fd, p, (uint)h.Addrs[i].Length);
            if (rc == 0)
            {
                Libc.fcntl(fd, Libc.F_SETFL, fl);
                Established(h, fd);
                return;
            }
            if (Libc.Errno != Libc.EINPROGRESS)
            {
                Sys.Close(fd);
                continue;
            }
            h.PendFd = fd;
            h.PendUntilNs = Sys.MonoNs() + 3 * NsPerS;
            return;
        }
        Failed(h);
    }

    /// The pending connect failed or timed out: the next address, if any.
    void PendFailed(Host h)
    {
        if (h.PendFd >= 0) Sys.Close(h.PendFd);
        h.PendFd = -1;
        h.AddrI += 1;
        ConnectNext(h);
    }

    internal void Established(Host h, int fd)
    {
        h.Conn = new Proto.Conn(fd);
        var b = new Codec.Buf();
        int at = Proto.Begin(b, Proto.Req.Info);
        Proto.End(b, at);
        at = Proto.Begin(b, Proto.Req.Subscribe);
        Proto.End(b, at);
        try { h.Conn.Send(b.RO()); }
        catch (ZErr)
        {
            Lost(h);
            return;
        }
        h.State = State.Live;
        h.LiveSeen = false;
        h.Prefilled = false;
        h.Filled = false;
        h.BackoffMs = 0;
        h.ReconnectAtNs = 0;
        h.LastFrameNs = Sys.MonoNs();
    }

    static void Schedule(Host h)
    {
        h.BackoffMs = h.BackoffMs == 0 ? 1000 : Math.Min(h.BackoffMs * 2, 10_000);
        h.ReconnectAtNs = Sys.MonoNs() + h.BackoffMs * NsPerMs;
        h.State = State.Down;
    }

    void Failed(Host h)
    {
        if (h.PendFd >= 0) Sys.Close(h.PendFd);
        h.PendFd = -1;
        h.Res?.Abandon();
        h.Res = null;
        Schedule(h);
    }

    internal void Lost(Host h)
    {
        h.Conn?.Dispose();
        h.Conn = null;
        Schedule(h);
    }

    /// The pollfds to wait on (connections and pending connects).
    public int Fds(Span<PollFd> output)
    {
        fdN = 0;
        if (!Open_) return 0;
        for (int i = 0; i < Hosts.Length; i++)
        {
            var h = Hosts[i];
            if (fdN == output.Length) break;
            if (h.Conn != null) output[fdN] = new PollFd { fd = h.Conn.Fd, events = Libc.POLLIN, revents = 0 };
            else if (h.PendFd >= 0) output[fdN] = new PollFd { fd = h.PendFd, events = Libc.POLLOUT, revents = 0 };
            else continue;
            fdHost[fdN] = i;
            fdN += 1;
        }
        return fdN;
    }

    /// Handle poll results for the Fds() set; true when something changed.
    public bool Handle(ReadOnlySpan<PollFd> pfds)
    {
        bool changed = false;
        int n = Math.Min(pfds.Length, fdN);
        for (int k = 0; k < n; k++)
        {
            var p = pfds[k];
            if (p.revents == 0) continue;
            var h = Hosts[fdHost[k]];
            changed = true;
            if (h.PendFd >= 0 && p.fd == h.PendFd)
            {
                int err = 0;
                uint elen = 4;
                Libc.getsockopt(h.PendFd, Libc.SOL_SOCKET, Libc.SO_ERROR, &err, &elen);
                if (err != 0 || (p.revents & (Libc.POLLERR | Libc.POLLHUP | Libc.POLLNVAL)) != 0)
                {
                    PendFailed(h);
                    continue;
                }
                int fd = h.PendFd;
                h.PendFd = -1;
                int fl = Libc.fcntl(fd, Libc.F_GETFL, 0);
                Libc.fcntl(fd, Libc.F_SETFL, fl & ~Libc.O_NONBLOCK);
                Established(h, fd);
                continue;
            }
            if (h.Conn is Proto.Conn cn)
            {
                bool alive;
                try { alive = cn.Fill(0); }
                catch (ZErr) { continue; }
                if (!alive)
                {
                    Lost(h);
                    continue;
                }
                h.LastFrameNs = Sys.MonoNs();
                Drain(h);
            }
        }
        return changed;
    }

    static readonly byte[] TopReq = { 4, 0, 0, 0, (byte)'p', 0, 1, 0 }; // cpu, n = 1

    /// Timers: pending connects that took too long, silent connections,
    /// reconnects that are due. True when something changed.
    public bool Tick()
    {
        if (!Open_) return false;
        ulong now = Sys.MonoNs();
        bool changed = false;
        foreach (var h in Hosts)
        {
            if (h.Dup) continue;
            if (h.Res != null)
            {
                TakeResolve(h);
                if (h.Res == null) changed = true;
                else if (now >= h.PendUntilNs)
                {
                    Failed(h); // a lookup that does not finish
                    changed = true;
                }
            }
            if (h.PendFd >= 0 && now >= h.PendUntilNs)
            {
                PendFailed(h);
                changed = true;
            }
            if (h.Conn is Proto.Conn cn && h.Have && (h.Info.Get("procs") ?? "").Length > 0 && Z.SatSubU(now, h.TopReqNs) >= 5 * NsPerS)
            {
                h.TopReqNs = now;
                try { cn.Send(TopReq); } catch (ZErr) { }
            }
            if (h.Conn != null)
            {
                ulong quiet = Math.Max(3UL * h.IntervalS * NsPerS, 10 * NsPerS);
                if (Z.SatSubU(now, h.LastFrameNs) > quiet)
                {
                    Lost(h);
                    changed = true;
                }
            }
            if (h.Conn == null && h.PendFd < 0 && h.ReconnectAtNs != 0 && now >= h.ReconnectAtNs)
            {
                h.ReconnectAtNs = 0;
                StartConnect(h);
                changed = true;
            }
        }
        return changed;
    }

    /// Milliseconds until the next timer (capped at 1000).
    public int TimeoutMs()
    {
        if (!Open_) return 1000;
        ulong now = Sys.MonoNs();
        ulong t = 1000 * NsPerMs;
        foreach (var h in Hosts)
        {
            if (h.ReconnectAtNs != 0) t = Math.Min(t, Z.SatSubU(h.ReconnectAtNs, now));
            if (h.PendFd >= 0) t = Math.Min(t, Z.SatSubU(h.PendUntilNs, now));
            // a lookup is checked for its answer every 50 ms
            if (h.Res != null) t = Math.Min(t, 50 * NsPerMs);
        }
        return (int)(t / NsPerMs + 1);
    }

    /// Headless: wait until every visible host has a live frame (or failed),
    /// at most `ms`.
    public void Gather(ulong ms)
    {
        ulong until = Sys.MonoNs() + ms * NsPerMs;
        var pfds = new PollFd[MaxHosts];
        while (Sys.MonoNs() < until)
        {
            bool done = true;
            bool resolving = false;
            foreach (var h in Hosts)
            {
                if (!h.Dup && !(h.LiveSeen && h.Filled) && h.State != State.Down) done = false;
                if (h.Res != null)
                {
                    TakeResolve(h);
                    resolving = resolving || h.Res != null;
                }
            }
            if (done) break;
            int n = Fds(pfds);
            if (n == 0 && !resolving) break;
            fixed (PollFd* pp = pfds) Libc.poll(pp, (nuint)n, resolving ? 20 : 100);
            Handle(pfds.AsSpan(0, n));
            // only pending-connect timeouts here: no reconnects in a dump
            ulong now = Sys.MonoNs();
            foreach (var h in Hosts) if (h.PendFd >= 0 && now >= h.PendUntilNs) PendFailed(h);
        }
    }

    // ------------------------------------------------------------ frames

    internal void Drain(Host h)
    {
        var cn = h.Conn;
        if (cn == null) return;
        while (true)
        {
            Proto.Frame fr;
            try
            {
                if (cn.Poll() is not Proto.Frame f) break;
                fr = f;
            }
            catch (ZErr) { break; }
            switch (fr.Ty)
            {
                case (byte)'D':
                    try { OnDirectory(h, fr); } catch (ZErr) { }
                    if (!h.Prefilled) Prefill(h);
                    break;
                case (byte)'L':
                    try { OnLive(h, fr); } catch (ZErr) { }
                    break;
                case (byte)'R':
                    OnResult(h, fr);
                    break;
                case (byte)'P':
                    OnTop(h, fr.PayloadStr());
                    break;
                case (byte)'I':
                    h.Info.Set(fr.PayloadStr());
                    if (h.Info.Num("interval") is double iv) h.IntervalS = (uint)Math.Max(1, Sys.ClampUsize(iv, 3600));
                    MarkDups();
                    // a duplicate's connection is closed: `cn` is gone
                    if (h.Conn == null) return;
                    break;
            }
        }
    }

    static void OnTop(Host h, string payload)
    {
        var hdr = new Procs.Header();
        var rows = new Procs.Row[1];
        if (Procs.Parse(payload, hdr, rows) == 0)
        {
            h.TopLen = 0;
            h.TopName = "";
            return;
        }
        // 32 characters, then at most 32 bytes ending on a character
        // boundary (a daemon other than ours may send any name)
        int n = Sys.Utf8Prefix(Tui.Ucut(rows[0].Name, 32), 32).Length;
        h.TopName = rows[0].Name.Substring(0, n);
        h.TopLen = n;
        h.TopCpu = rows[0].Cpu;
    }

    static readonly string[] PrefillNames = { "cpu", "mem.used", "mem.total", "p.sys", "p.cpu", "p.gpu", "p.ane", "p.dram", "p.display", "p.apu", "p.apu.cpu", "p.apu.soc", "p.apu.gfx", "p.pkg" };
    const int PrefillSamples = 300;

    /// Ask for the last few minutes so the histories start full (the
    /// answer replaces the rings in OnResult).
    void Prefill(Host h)
    {
        h.Prefilled = true;
        var cn = h.Conn;
        if (cn == null) return;
        var names = new List<string>(PrefillNames);
        var gd = new Tui.GpuDesc[Tui.MaxGpus];
        int ng = Tui.App.GpusOf(h.Info, gd);
        for (int i = 0; i < ng; i++)
        {
            if (names.Count + 2 > 24) break;
            names.Add(Cap(16, Pre(gd[i]) + ".u"));
            names.Add(Cap(16, Pre(gd[i]) + ".pw"));
        }
        uint step = h.IntervalS;
        long end = Sys.Now();
        var b = new Codec.Buf();
        Proto.EncodeQuery(b, end - (long)PrefillSamples * step, end, step, names);
        try { cn.Send(b.RO()); } catch (ZErr) { }
    }

    /// A value lookup in one bucket of a query result.
    sealed class Look : Tui.ILook
    {
        readonly Proto.RFrame r;
        readonly int i;
        public Look(Proto.RFrame r, int i)
        {
            this.r = r;
            this.i = i;
        }
        public double? Get(string name)
        {
            var s = r.Find(name);
            if (s == null) return null;
            var bk = s.B[i];
            if (bk.N == 0) return null;
            return (double)bk.Avg / (s.Scale == 0 ? 1 : s.Scale);
        }
    }

    void OnResult(Host h, Proto.Frame fr)
    {
        Proto.RFrame r;
        try { r = Proto.DecodeResult(fr.Data, fr.Off, fr.Len); }
        catch (ZErr) { return; }
        var gd = new Tui.GpuDesc[Tui.MaxGpus];
        int ng = Tui.App.GpusOf(h.Info, gd);
        h.HCpu.Clear();
        h.HRam.Clear();
        h.HWatts.Clear();
        for (int gi = 0; gi < h.HGpu.Length; gi++) h.HGpu[gi].Clear();
        for (int i = 0; i < (int)r.Nb; i++)
        {
            var lk = new Look(r, i);
            h.HCpu.Push(lk.Get("cpu"));
            for (int gi = 0; gi < MaxGpuRows; gi++)
                h.HGpu[gi].Push(gi < ng ? lk.Get(Cap(16, Pre(gd[gi]) + ".u")) : null);
            h.HRam.Push(RamPct(lk.Get));
            h.HWatts.Push(Tui.App.PowerOf(h.Info, lk).Total);
        }
        // the newest live value, so the rings end where the meters are
        if (h.Have) PushHist(h);
        h.Filled = true;
    }

    /// Hide every host that reports the same name as an earlier, visible
    /// one. Run over all hosts after each info frame, so the earlier entry
    /// wins whichever host answers first.
    internal void MarkDups()
    {
        for (int i = 0; i < Hosts.Length; i++)
        {
            var h = Hosts[i];
            if (h.Dup) continue;
            string? name = h.Info.Get("host");
            if (name == null) continue;
            for (int j = 0; j < i; j++)
            {
                var o = Hosts[j];
                if (o.Dup) continue;
                string? on = o.Info.Get("host");
                if (on == null) continue;
                if (on == name)
                {
                    // hidden for good: drop its connection, and a reconnect
                    // in progress (its info is kept from the last connection)
                    h.Dup = true;
                    h.Conn?.Dispose();
                    h.Conn = null;
                    if (h.PendFd >= 0) Sys.Close(h.PendFd);
                    h.PendFd = -1;
                    h.Res?.Abandon();
                    h.Res = null;
                    h.ReconnectAtNs = 0;
                    h.State = State.Idle;
                    break;
                }
            }
        }
    }

    static void OnDirectory(Host h, Proto.Frame fr)
    {
        var r = new Codec.Reader(fr.Data, fr.Off, fr.Len);
        r.U32();
        int n = r.U16();
        h.Dir.Reset(n);
        for (int i = 0; i < n; i++)
        {
            try
            {
                string name = Proto.ReadStr16(ref r);
                uint scale = r.U32();
                h.Dir.Set(i, name, scale);
            }
            catch (ZErr)
            {
                h.Dir.Keep(i);
                throw;
            }
        }
    }

    internal static void OnLive(Host h, Proto.Frame fr) => OnLive(h, fr.Data, fr.Off, fr.Len);

    internal static void OnLive(Host h, byte[] data, int off, int len)
    {
        var r = new Codec.Reader(data, off, len);
        long t = r.I64();
        int n = r.U16();
        for (int i = 0; i < n; i++)
        {
            int v = r.I32();
            if (i < h.Dir.Vals.Length) h.Dir.Vals[i] = v == Proto.NONE ? Series.MISSING : v;
        }
        h.LastT = t;
        h.Have = true;
        h.LiveSeen = true;
        PushHist(h);
    }

    /// Append the current values to the host's history rings.
    public static void PushHist(Host h)
    {
        var d = h.Dir;
        h.HCpu.Push(d.Get("cpu"));
        var gd = new Tui.GpuDesc[Tui.MaxGpus];
        int ng = Tui.App.GpusOf(h.Info, gd);
        for (int i = 0; i < MaxGpuRows; i++)
            h.HGpu[i].Push(i < ng ? d.Get(Cap(32, Pre(gd[i]) + ".u")) : null);
        h.HRam.Push(RamPct(d.Get));
        h.HWatts.Push(Tui.App.PowerOf(h.Info, d).Total);
    }

    static double? RamPct(Func<string, double?> get)
    {
        if (get("mem.used") is not double u) return null;
        if (get("mem.total") is not double t) return null;
        return t > 0 ? 100 * u / t : null;
    }

    /// A GPU's series prefix ("g0", "a1", "m0").
    static string Pre(Tui.GpuDesc g) => g.Prefix.Substring(0, g.Plen);

    /// std.fmt.bufPrint into a `cap`-byte buffer, `catch ""`.
    static string Cap(int cap, string s) => s.Length > cap ? "" : s;

    static string Human(int cap, double n, string suffix) => Tui.Human(n, suffix, cap);
    static string WattsStr(int cap, double w) => Tui.WattsStr(w, cap);

    /// A history ring as a graph source.
    sealed class HistSrc : Graph.ISrc
    {
        readonly Tui.Hist h;
        public HistSrc(Tui.Hist h) { this.h = h; }
        public float? At(int n, int i) => h.At(n, i);
    }

    // ---------------------------------------------------------------- drawing

    static Btheme.Theme T_() => Btheme.Cur;
    static Term.Style St(Term.Ink k) => new Term.Style { Fg = k };
    static Term.Style TitleSt() => new Term.Style { Fg = T_().Title, Bold = true };
    static Term.Style HiSt() => new Term.Style { Fg = T_().HiFg, Bold = true };
    static Term.Style Gtext() => St(T_().GraphText);
    static Term.Style WarnSt() => St(T_().Available.E);
    static Term.Style BoldSt() => new Term.Style { Bold = true };
    static Term.Style PctStyle(double? p)
    {
        if (p is not double v) return St(T_().InactiveFg);
        return St(T_().Cpu.At(v / 100));
    }

    /// Zig @min/@max on floats: a NaN operand yields the other one.
    static double ZMin(double a, double b) => double.IsNaN(a) ? b : double.IsNaN(b) ? a : Math.Min(a, b);
    static double ZMax(double a, double b) => double.IsNaN(a) ? b : double.IsNaN(b) ? a : Math.Max(a, b);
    /// std.math.clamp: @max(lo, @min(v, hi)) (NaN becomes hi).
    static double ZClamp(double v, double lo, double hi) => ZMax(lo, ZMin(v, hi));

    // a rectangle (copied by value, as in Zig)
    struct Rect
    {
        public int X, Y, W, H;
        public Rect(int x, int y, int w, int h)
        {
            X = x;
            Y = y;
            W = w;
            H = h;
        }
    }

    /// Writes clipped to a rectangle; a write starting outside it counts in
    /// Screen.Clipped (the layout test requires none).
    readonly struct Reg
    {
        public readonly Term.Screen S;
        public readonly Rect R;
        public Reg(Term.Screen s, Rect r)
        {
            S = s;
            R = r;
        }

        public void Put(int x, int y, int ch, Term.Style sty)
        {
            if (x >= R.W || y >= R.H)
            {
                S.Clipped += 1;
                return;
            }
            S.Put(R.X + x, R.Y + y, ch, sty);
        }
        public int Text(int x, int y, string str, Term.Style sty)
        {
            if (str.Length == 0) return 0;
            if (x >= R.W || y >= R.H)
            {
                S.Clipped += 1;
                return 0;
            }
            return S.Text(R.X + x, R.Y + y, str, sty, R.W - x);
        }
        public void TextR(int end, int y, string str, Term.Style sty)
        {
            int n = Tui.Ulen(str);
            if (n == 0 || n > end) return;
            Text(end - n, y, str, sty);
        }
        public Reg Sub(int x, int y, int w, int h)
        {
            int cx = Math.Min(x, R.W);
            int cy = Math.Min(y, R.H);
            return new Reg(S, new Rect(R.X + cx, R.Y + cy, Math.Min(w, R.W - cx), Math.Min(h, R.H - cy)));
        }
        public void GraphAt(int x, int y, int w, int h, Tui.Hist src, Graph.Opts o)
        {
            if (w == 0 || h == 0) return;
            if (x + w > R.W || y + h > R.H)
            {
                S.Clipped += 1;
                return;
            }
            Graph.Draw(S, R.X + x, R.Y + y, w, h, new HistSrc(src), o);
        }
        public void Meter(int x, int w, double? pct, Graph.Grad grad)
        {
            if (w == 0) return;
            if (x + w > R.W || R.H == 0)
            {
                S.Clipped += 1;
                return;
            }
            Graph.Meter(S, R.X + x, R.Y, w, pct, new Graph.MeterOpts { Grad = grad, Empty = T_().MeterBg });
        }
    }

    static void Frame(Term.Screen s, Rect r, Term.Ink col)
    {
        var g = new Reg(s, r);
        if (r.W < 2 || r.H < 2) return;
        var b = St(col);
        bool rd = Btheme.Opts_.Rounded;
        g.Put(0, 0, rd ? 0x256D : 0x250C, b);
        g.Put(r.W - 1, 0, rd ? 0x256E : 0x2510, b);
        g.Put(0, r.H - 1, rd ? 0x2570 : 0x2514, b);
        g.Put(r.W - 1, r.H - 1, rd ? 0x256F : 0x2518, b);
        for (int x = 1; x < r.W - 1; x++)
        {
            g.Put(x, 0, 0x2500, b);
            g.Put(x, r.H - 1, 0x2500, b);
        }
        for (int y = 1; y < r.H - 1; y++)
        {
            g.Put(0, y, 0x2502, b);
            g.Put(r.W - 1, y, 0x2502, b);
        }
    }

    readonly struct Seg
    {
        public readonly string T;
        public readonly Term.Style St;
        public Seg(string t, Term.Style st)
        {
            T = t;
            St = st;
        }
    }

    static int TagWidth(Seg[] segs)
    {
        int n = 2;
        foreach (var sg in segs) n += Tui.Ulen(sg.T);
        return n;
    }

    /// "┐text┌" in row y of r at column x; skipped when it does not fit.
    static int Tag(Term.Screen s, Rect r, int x, int y, Term.Ink col, params Seg[] segs)
    {
        int w = TagWidth(segs);
        if (x < 1 || x + w + 1 > r.W || w == 2) return 0;
        var g = new Reg(s, r);
        bool bottom = y > 0;
        g.Put(x, y, bottom ? 0x2518 : 0x2510, St(col));
        int cx = x + 1;
        foreach (var sg in segs) cx += g.Text(cx, y, sg.T, sg.St);
        g.Put(cx, y, bottom ? 0x2514 : 0x250C, St(col));
        return w;
    }

    static int TagR(Term.Screen s, Rect r, int end, int y, Term.Ink col, params Seg[] segs)
    {
        int w = TagWidth(segs);
        if (end < w + 1) return 0;
        return Tag(s, r, end - w, y, col, segs);
    }

    static void PaintTheme(Term.Screen s)
    {
        var fg = T_().MainFg;
        var bgk = T_().MainBg;
        bool bg = Btheme.Opts_.Background;
        var back = s.Back;
        for (int i = 0; i < back.Length; i++)
        {
            if (back[i].St.Fg.Kind_ == Term.Ink.Kind.Default) back[i].St.Fg = fg;
            if (bg && back[i].St.Bg.Kind_ == Term.Ink.Kind.Default) back[i].St.Bg = bgk;
        }
    }

    static Term.Ink BoxInk(int i)
    {
        var t = T_();
        return (i % 4) switch
        {
            0 => t.CpuBox,
            1 => t.MemBox,
            2 => t.NetBox,
            _ => t.ProcBox,
        };
    }

    static readonly string[] Superscript = { B.U("¹"), B.U("²"), B.U("³"), B.U("⁴"), B.U("⁵"), B.U("⁶"), B.U("⁷"), B.U("⁸"), B.U("⁹") };

    /// Smallest card that shows CPU, RAM and the info line (border included):
    /// below it the view scrolls instead of squeezing the cards.
    public const int CardMin = 5;

    /// Cards in a grid: `Cols` per row, `Rows` rows in all, `Vis` of them on
    /// screen from row `First`; `Avail` rows for the cards (the rest is the
    /// footer). Scrolls when every row does not fit at CardMin. A value type:
    /// Zig copies it.
    public struct Grid
    {
        public int Cols = 1;
        public int Rows = 0;
        public int Vis = 0;
        public int First = 0;
        public int Avail = 0;
        public bool Footer = false;

        public Grid() { }

        public readonly bool Scrolls() => Vis < Rows;
        public readonly int MaxFirst() => Rows - Vis;
        /// Height of visible row `ri` (rows share the space, the first ones
        /// get the remainder).
        public readonly int RowH(int ri)
        {
            if (Vis == 0) return 0;
            return Avail / Vis + (ri < Avail % Vis ? 1 : 0);
        }
        /// Hosts above and below the visible rows.
        public readonly int Above() => First * Cols;
        public readonly int Below(int n) => Math.Max(0, n - (First + Vis) * Cols);
    }

    public static Grid GridFor(int w, int h, int n, int scroll)
    {
        // columns: in a short pane (under 24 rows) the hosts sit side by side,
        // as many as get 32 columns each, like the host view's strip; otherwise
        // two on wide screens, or when one column would leave boxes shorter
        // than their content
        var g = new Grid { Footer = h >= 12 };
        g.Avail = g.Footer ? h - 1 : h;
        g.Cols = n == 0 ? 1 : h < 24 ? Math.Clamp(w / 32, 1, n) : n >= 2 && (w >= 160 || (w >= 100 && g.Avail / n < 6)) ? 2 : 1;
        g.Rows = (n + g.Cols - 1) / g.Cols;
        g.Vis = g.Rows;
        if (g.Rows > 0 && g.Avail / g.Rows < CardMin)
        {
            // a short pane that scrolls gets a footer row for the "more" counts
            if (!g.Footer && h >= 4)
            {
                g.Footer = true;
                g.Avail = h - 1;
            }
            g.Vis = Math.Clamp(g.Avail / CardMin, 1, g.Rows);
        }
        g.First = Math.Min(scroll, g.Rows - g.Vis);
        return g;
    }

    /// The whole fleet view: boxes in a grid, then the footer (or `status`).
    /// Clickable things (cards, the footer's keys and "more" counts) go to `hits`.
    public static void Draw(Fleet f, Term.Screen s, string status, Tui.Hits? hits)
    {
        var vis = new List<Host>(f.Hosts.Length);
        foreach (var h in f.Hosts) if (!h.Dup) vis.Add(h);
        int nv = vis.Count;
        var g = GridFor(s.W, s.H, nv, f.Scroll);
        f.Grid_ = g;
        f.Scroll = g.First;
        int y = 0;
        for (int vi = 0; vi < g.Vis; vi++)
        {
            int ri = g.First + vi;
            int bh = g.RowH(vi);
            int first = ri * g.Cols;
            int inRow = Math.Min(g.Cols, nv - first);
            int x = 0;
            for (int ci = 0; ci < inRow; ci++)
            {
                int bw = s.W / inRow + (ci < s.W % inRow ? 1 : 0);
                var h = vis[first + ci];
                HostBox(s, new Rect(x, y, bw, bh), h, first + ci);
                hits?.Add(x, y, bw, bh, Tui.Act.Host(h.Idx));
                x += bw;
            }
            y += bh;
        }
        // footer
        if (g.Footer)
        {
            int fy = s.H - 1;
            int up = g.Above();
            int down = g.Below(nv);
            // only while there is something to scroll to; kept in view (the
            // other hints, or a status message, give way to them)
            var more = new[]
            {
                new Tui.Hint(up > 0 ? Cap(24, B.U("▲ ") + Z.D(up) + " more") : "", Tui.Act.Nav(Tui.Nav.PageUp)),
                new Tui.Hint(down > 0 ? Cap(24, B.U("▼ ") + Z.D(down) + " more") : "", Tui.Act.Nav(Tui.Nav.PageDown)),
            };
            if (status.Length > 0)
            {
                var segs = new[] { new Tui.Hint(status, st: St(T_().Available.E)), more[0], more[1] };
                Tui.HintLine(s, fy, s.W, segs, 1, hits);
            }
            else
            {
                var segs = new[]
                {
                    new Tui.Hint("q quits"),
                    new Tui.Hint("f host view", Tui.Act.Key((byte)'f')),
                    new Tui.Hint(Cap(24, "1-" + Z.D(Math.Max(Math.Min(f.Hosts.Length, 9), 1)) + " open a host")),
                    new Tui.Hint(Cap(24, Z.D(nv) + " hosts")),
                    // past the fleet's MaxHosts: counted, never shown
                    new Tui.Hint(f.Extra > 0 ? Cap(32, "+" + Z.D(f.Extra) + " not shown") : ""),
                    more[0],
                    more[1],
                };
                Tui.HintLine(s, fy, s.W, segs, segs.Length - 2, hits);
            }
        }
        PaintTheme(s);
    }

    static readonly string SReconnected = B.U("reconnected · waiting…");
    static readonly string SLoading = B.U("loading…");
    static readonly string SConnecting = B.U("connecting…");
    static readonly string SWaiting = B.U("waiting…");

    internal static (string t, bool warn) StateLabel(Host h)
    {
        ulong now = Sys.MonoNs();
        switch (h.State)
        {
            case State.Live:
                if (h.Have && h.LiveSeen)
                {
                    ulong age = Z.SatSubU(now, h.LastFrameNs) / NsPerS;
                    return age > 2UL * h.IntervalS ? (Cap(64, Z.D(age) + "s ago"), true) : ("live", false);
                }
                return h.Have ? (SReconnected, true) : (SLoading, false);
            case State.Connecting:
                return (SConnecting, false);
            case State.Idle:
                return (h.Have ? "paused" : "", false);
            default:
                {
                    ulong secs = Math.Max(1, (Z.SatSubU(h.ReconnectAtNs, now) + NsPerS - 1) / NsPerS);
                    return (h.Have ? Cap(64, B.U("lost · retrying in ") + Z.D(secs) + "s") : Cap(64, "unreachable, retrying in " + Z.D(secs) + "s"), true);
                }
        }
    }

    static void HostBox(Term.Screen s, Rect r, Host h, int i)
    {
        if (r.W < 4 || r.H < 2) return;
        var col = BoxInk(i);
        Frame(s, r, col);
        string num = h.Idx < Superscript.Length ? Superscript[h.Idx] : "";
        string name = h.Label();
        int x = 2;
        x += Tag(s, r, x, 0, col, new Seg(num, HiSt()), new Seg(Tui.Ucut(name, Math.Max(0, r.W - 6)), TitleSt()));
        var sl = StateLabel(h);
        double? pw = null;
        if (h.Have) pw = Tui.App.PowerOf(h.Info, h.Dir).Total;
        int end = r.W - 1;
        if (pw is double w0)
        {
            string t = Cap(24, B.U("↯") + WattsStr(16, w0));
            if (end > x + Tui.Ulen(t) + 4) end = Math.Max(0, end - TagR(s, r, end, 0, col, new Seg(t, St(T_().Available.E))));
        }
        // battery, as the host view shows it: BAT▼ 82% with a short meter
        if (h.Have && h.Dir.Get("batt") is double bp)
        {
            bool charging = (h.Dir.Get("ac") ?? 0) > 0;
            string sym = bp >= 99.5 && charging ? B.U("■") : charging ? B.U("▲") : B.U("▼");
            string bt = Cap(24, "BAT" + sym + " " + Z.D(bp, 0) + "%");
            var bst = bp < 20 && !charging ? WarnSt() : TitleSt();
            const int mw = 8;
            if (end > x + Tui.Ulen(bt) + mw + 3 + 12)
            {
                int w = Tui.Ulen(bt) + 1 + mw + 2;
                int bx = end - w;
                Tag(s, r, bx, 0, col, new Seg(bt, bst));
                int mx = bx + 1 + Tui.Ulen(bt);
                // the meter sits inside the tag, before its closing corner
                s.Put(r.X + mx, r.Y, ' ', new Term.Style());
                Graph.Meter(s, r.X + mx + 1, r.Y, mw, bp, new Graph.MeterOpts { Grad = T_().Cpu, Empty = T_().MeterBg, Reverse = true });
                s.Put(r.X + mx + 1 + mw, r.Y, 0x250C, St(col));
                end = bx;
            }
            else if (end > x + Tui.Ulen(bt) + 4 + 12) end = Math.Max(0, end - TagR(s, r, end, 0, col, new Seg(bt, bst)));
        }
        if (sl.t.Length > 0 && end > x + Tui.Ulen(sl.t) + 3) TagR(s, r, end, 0, col, new Seg(sl.t, sl.warn ? WarnSt() : Gtext()));
        // bottom border: CPU model
        if (h.Info.Get("cpu") is string model && r.H > 2 && Tui.Privacy < 2)
        {
            string mc = Tui.Ucut(model, Math.Max(0, r.W - 8));
            if (Tui.Ulen(mc) > 4) Tag(s, r, 2, r.H - 1, col, new Seg(mc, Gtext()));
        }
        var inn = new Reg(s, r).Sub(1, 1, r.W - 2, r.H - 2);
        if (inn.R.W == 0 || inn.R.H == 0) return;
        if (!h.Have)
        {
            string msg = sl.t.Length > 0 ? sl.t : SWaiting;
            string m = Tui.Ucut(msg, inn.R.W);
            inn.Text(Math.Max(0, inn.R.W - Tui.Ulen(m)) / 2, inn.R.H / 2, m, sl.warn ? WarnSt() : Gtext());
            return;
        }
        Body(inn, h);
    }

    static void Body(Reg inn, Host h)
    {
        var d = h.Dir;
        var gd = new Tui.GpuDesc[Tui.MaxGpus];
        int ngAll = Tui.App.GpusOf(h.Info, gd);
        int H = inn.R.H;
        // rows by priority: CPU, RAM, info, first GPU, more GPUs
        bool hasRam = d.Map.ContainsKey("mem.total");
        int wantGpu = Math.Min(ngAll, MaxGpuRows);
        int left = H;
        left = Math.Max(0, left - 1); // cpu
        bool ramOn = hasRam && left > 0;
        if (ramOn) left -= 1;
        bool infoOn = left > 0;
        if (infoOn) left -= 1;
        wantGpu = Math.Min(wantGpu, left);
        left -= wantGpu;
        int y = 0;
        // spare rows: CPU history above the meters, GPU mirrored below it
        if (left >= 2)
        {
            int gh = left;
            int w = inn.R.W;
            bool mirror = wantGpu > 0 && gh >= 4;
            int upH = mirror ? gh - gh / 2 : gh;
            inn.GraphAt(0, 0, w, upH, h.HCpu, new Graph.Opts { Grad = T_().Cpu });
            if (mirror) inn.GraphAt(0, upH, w, gh - upH, h.HGpu[0], new Graph.Opts { Grad = T_().Cpu, Dir = Graph.Dir.Down });
            // labels over the graph's left edge
            inn.Text(0, 0, "cpu", Gtext());
            if (mirror) inn.Text(0, gh - 1, "gpu", Gtext());
            y = gh;
        }
        // CPU ■■■■■■ 42% ⣀⣤⣶ 66°C
        {
            string right = d.Get("t.cpu") is double t ? Cap(16, Z.D(t, 0) + B.U("°C")) : "";
            MeterRow(inn.Sub(0, y, inn.R.W, 1), "CPU", d.Get("cpu"), h.HCpu, right, T_().Cpu);
            y += 1;
        }
        for (int gi = 0; gi < wantGpu; gi++)
        {
            var g = gd[gi];
            string pre = Pre(g);
            bool amd = g.Kind == Tui.GpuKind.Amd;
            double? used = d.Get(Cap(32, pre + "." + (amd ? "vram" : "mem")));
            double? total = d.Get(Cap(32, pre + "." + (amd ? "vramt" : "memt")));
            string right = used is double u && total is double tt && tt > 0 ? Cap(40, Human(16, u * 1048576, "") + "/" + Human(16, tt * 1048576, "")) : "";
            string label = ngAll > 1 ? Cap(8, "GPU" + Z.D(gi)) : "GPU";
            MeterRow(inn.Sub(0, y, inn.R.W, 1), label, d.Get(Cap(32, pre + ".u")), h.HGpu[gi], right, T_().Cpu);
            y += 1;
        }
        if (ramOn)
        {
            RamRow(inn.Sub(0, y, inn.R.W, 1), d);
            y += 1;
        }
        if (infoOn) InfoRow(inn.Sub(0, y, inn.R.W, 1), h);
    }

    /// "LBL ■■■■■■ 42% ⣀⣤⣶ right": label, meter, %, optional history, right text
    /// (dropped first when narrow).
    static void MeterRow(Reg g, string label, double? pct, Tui.Hist hist, string rightIn, Graph.Grad grad)
    {
        int w = g.R.W;
        int lw = Math.Max(Tui.Ulen(label), 3) + 1;
        if (w < lw + 5)
        {
            g.Text(0, 0, label, BoldSt());
            g.TextR(w, 0, pct is double p0 ? Cap(8, Z.D(p0, 0) + "%") : "n/a", PctStyle(pct));
            return;
        }
        string right = rightIn;
        if (w < lw + 5 + 4 + Tui.Ulen(right) + 1) right = "";
        int rw = right.Length > 0 ? Tui.Ulen(right) + 1 : 0;
        int room = w - lw - 5 - rw;
        int spark = room >= 24 ? room / 3 : 0;
        int mw = Math.Max(0, room - (spark > 0 ? spark + 1 : 0));
        g.Text(0, 0, label, BoldSt());
        if (mw > 0) g.Meter(lw, mw, pct, grad);
        g.TextR(lw + mw + 5, 0, pct is double p ? Cap(8, Z.D(p, 0) + "%") : "n/a", PctStyle(pct));
        if (spark > 0) g.GraphAt(lw + mw + 6, 0, spark, 1, hist, new Graph.Opts { Top = 100, Color = Graph.ColorBy.Value, Grad = grad, Baseline = T_().InactiveFg });
        if (right.Length > 0) g.TextR(w, 0, right, new Term.Style());
    }

    /// vitals' four memory kinds in the theme's hues (as the btop mem box).
    static Term.Ink[] MemInks()
    {
        var t = T_();
        var u = t.Used.E;
        var cc = t.Cached.E;
        var comp = Term.Ink.Rgb((byte)((u.R8() + cc.R8()) / 2), (byte)((u.G8() + cc.G8()) / 2), (byte)((u.B8() + cc.B8()) / 2));
        return new[] { u, t.Available.E, comp, t.Cached.M };
    }

    /// RAM ■■■■■■■■ 33% 20.4G/62.7G with app / wired / comp / cache stacked.
    static void RamRow(Reg g, Tui.Dir d)
    {
        if (d.Get("mem.total") is not double total) return;
        string? compName = d.Map.ContainsKey("mem.comp") ? "mem.comp" : d.Map.ContainsKey("zram.mem") ? "zram.mem" : null;
        var v = new double[] { d.Get("mem.app") ?? 0, d.Get("mem.wired") ?? 0, compName != null ? d.Get(compName) ?? 0 : 0, 0 };
        // hosts without the split: everything used is "app"
        if (v[0] == 0 && v[1] == 0) v[0] = d.Get("mem.used") ?? 0;
        double free = d.Get("mem.free") ?? 0;
        double rest = ZMax(0, total - v[0] - v[1] - v[2] - free);
        v[3] = ZMin(d.Get("mem.cache") ?? rest, rest);
        double used = v[0] + v[1] + v[2];
        double pct = 100 * used / ZMax(total, 1);
        int w = g.R.W;
        string right = Cap(40, Human(16, used * 1048576, "") + "/" + Human(16, total * 1048576, ""));
        if (w < 4 + 5 + 4 + Tui.Ulen(right) + 1) right = "";
        int rw = right.Length > 0 ? Tui.Ulen(right) + 1 : 0;
        g.Text(0, 0, "RAM", BoldSt());
        int bw = Math.Max(0, w - (4 + 5 + rw));
        var inks = MemInks();
        if (bw > 0)
        {
            double acc = 0;
            int drawn = 0;
            for (int k = 0; k < 4; k++)
            {
                acc += v[k];
                int upto = (int)Z.Round(ZClamp(acc / total, 0, 1) * bw);
                for (; drawn < upto; drawn++) g.Put(4 + drawn, 0, 0x25A0, new Term.Style { Fg = inks[k] });
            }
            for (; drawn < bw; drawn++) g.Put(4 + drawn, 0, 0x25A0, new Term.Style { Fg = T_().MeterBg });
        }
        if (w >= 4 + bw + 5) g.TextR(4 + bw + 5, 0, Cap(8, Z.D(pct, 0) + "%"), PctStyle(pct));
        if (right.Length > 0) g.TextR(w, 0, right, new Term.Style());
    }

    static readonly string Dot = B.U(" · ");

    /// "▼ 38K/s ▲ 14K/s · disk 12% · max 76°C · load 11.8", parts that do not
    /// fit are left out.
    static void InfoRow(Reg g, Host h)
    {
        var d = h.Dir;
        var parts = new List<string>(5);
        // network: physical interfaces only (as the main view's totals)
        double rx = 0;
        double tx = 0;
        bool anyNet = false;
        double? disk = null;
        double? tmax = null;
        foreach (var name in d.Names)
        {
            if (B.StartsWith(name, "n."))
            {
                bool isRx = B.EndsWith(name, ".rx");
                if ((!isRx && !B.EndsWith(name, ".tx")) || name.Length < 5) continue;
                string kind = h.Info.Get(Cap(64, "if." + name.Substring(2, name.Length - 5))) ?? "";
                if (kind != "ether" && kind != "wifi") continue;
                if (d.Get(name) is not double v) continue;
                anyNet = true;
                if (isRx) rx += v * 1024;
                else tx += v * 1024;
            }
            else if (B.StartsWith(name, "d.") && B.EndsWith(name, ".u"))
            {
                if (d.Get(name) is double u) disk = ZMax(disk ?? 0, u);
            }
            else if (B.StartsWith(name, "t.") || (name.Length > 3 && B.IsDigit(name[1]) && B.EndsWith(name, ".t")))
            {
                if (d.Get(name) is double t && t > 0 && t < 150) tmax = ZMax(tmax ?? 0, t);
            }
        }
        if (anyNet) parts.Add(Cap(48, B.U("▼") + Human(16, rx, "/s") + " " + B.U("▲") + Human(16, tx, "/s")));
        if (disk is double du) parts.Add(Cap(48, "disk " + Z.D(du, 0) + "%"));
        if (tmax is double tm) parts.Add(Cap(48, "max " + Z.D(tm, 0) + B.U("°C")));
        if (d.Get("load1") is double l) parts.Add(Cap(48, "load " + Z.D(l, 1)));
        // the busiest process (its name hidden at privacy 2)
        if (h.TopLen > 0 && h.TopCpu is double cpu)
            parts.Add(Tui.Privacy >= 2 ? Cap(48, "top " + Z.D(cpu, 0) + "%") : Cap(48, "top " + h.TopName.Substring(0, h.TopLen) + " " + Z.D(cpu, 0) + "%"));
        int x = 0;
        for (int i = 0; i < parts.Count; i++)
        {
            string t = parts[i];
            int sep = i > 0 ? 3 : 0;
            if (x + sep + Tui.Ulen(t) > g.R.W) continue;
            if (i > 0 && x > 0) x += g.Text(x, 0, Dot, Gtext());
            x += g.Text(x, 0, t, new Term.Style());
        }
    }
}
