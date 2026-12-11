// plug.zig: optional smart plug, whole-machine power at the wall (p.wall).
// A background thread polls the plug's local HTTP API every `interval`
// seconds and publishes the last reading; readings older than 3 intervals
// are dropped.
using System;
using System.Threading;

namespace Vitals;

public sealed unsafe class Plug : IDisposable
{
    public enum Kind { Shelly, Shelly1, Tasmota }

    sealed class State
    {
        public string Host = ""; // "host:port"
        public string Hostname = "";
        public volatile int KindV = (int)Kind.Shelly;
        public uint Channel;
        public uint IntervalS = 2;
        public long WattsBits;
        public long StampNs;
        public volatile bool Stop;
    }

    readonly State st;
    public uint Id;
    Thread? thread;

    public Plug(Config.PlugConf cfg, Series.Registry reg)
    {
        st = new State();
        string url = cfg.Url;
        if (url.StartsWith("http://", StringComparison.Ordinal)) url = url.Substring(7);
        if (url.StartsWith("https://", StringComparison.Ordinal)) throw new ZErr("HttpsUnsupported");
        int sl = url.IndexOf('/');
        if (sl >= 0) url = url.Substring(0, sl);
        if (url.Length == 0 || url.Length > 200) throw new ZErr("BadUrl");
        bool hasPort = url.LastIndexOf(':') >= 0 && url[0] != '[';
        st.Host = url + (hasPort ? "" : ":80");
        st.Hostname = hasPort ? url.Substring(0, url.LastIndexOf(':')) : url;
        st.KindV = (int)(cfg.Kind == "tasmota" ? Kind.Tasmota : cfg.Kind == "shelly1" ? Kind.Shelly1 : Kind.Shelly);
        st.Channel = cfg.Channel;
        st.IntervalS = Math.Max(cfg.Interval, 1);
        Id = reg.Add("p.wall", 10);
    }

    public void Dispose()
    {
        st.Stop = true;
        thread?.Join();
    }

    public void Sample(Series.Sample s)
    {
        if (thread == null)
        {
            try
            {
                thread = new Thread(() => Poll(st), 256 * 1024) { IsBackground = true, Name = "plug" };
                thread.Start();
            }
            catch (Exception) { thread = null; }
        }
        long stamp = Interlocked.Read(ref st.StampNs);
        if (stamp == 0 || (long)Sys.MonoNs() - stamp > 3L * st.IntervalS * 1_000_000_000L) return;
        s.SetF(Id, 10, BitConverter.Int64BitsToDouble(Interlocked.Read(ref st.WattsBits)));
    }

    static void Poll(State st)
    {
        var buf = new byte[16 * 1024];
        uint fails = 0;
        while (!st.Stop)
        {
            ulong t0 = Sys.MonoNs();
            if (ReadOnce(st, buf) is double w)
            {
                Interlocked.Exchange(ref st.WattsBits, BitConverter.DoubleToInt64Bits(w));
                Interlocked.Exchange(ref st.StampNs, (long)Sys.MonoNs());
                fails = 0;
            }
            else
            {
                fails++;
                if (st.KindV == (int)Kind.Shelly && fails >= 3) st.KindV = (int)Kind.Shelly1;
            }
            ulong periodMs = (ulong)st.IntervalS * 1000 * Math.Min((ulong)fails + 1, 15);
            while (!st.Stop && (Sys.MonoNs() - t0) / 1_000_000 < periodMs) Sys.SleepMs(100);
        }
    }

    static double? ReadOnce(State st, byte[] buf)
    {
        var kind = (Kind)st.KindV;
        string path = kind switch
        {
            Kind.Shelly => $"/rpc/Switch.GetStatus?id={st.Channel}",
            Kind.Shelly1 => $"/meter/{st.Channel}",
            _ => "/cm?cmnd=Status%208",
        };
        var body = HttpGet(st.Host, st.Hostname, path, buf);
        if (body == null) return null;
        return ParsePower(kind, body);
    }

    /// Minimal HTTP/1.0 GET with 3 s timeouts; returns the body.
    static string? HttpGet(string hostport, string hostname, string path, byte[] buf)
    {
        int fd;
        try { fd = Proto.Connect(hostport); } catch (ZErr) { return null; }
        try
        {
            // struct timeval {3, 0}: 16 bytes on both 64-bit platforms
            long* tv = stackalloc long[2];
            tv[0] = 3;
            tv[1] = 0;
            int rcvtimeo = Libc.IsMac ? 0x1006 : 20, sndtimeo = Libc.IsMac ? 0x1005 : 21;
            Libc.setsockopt(fd, Libc.SOL_SOCKET, rcvtimeo, tv, 16);
            Libc.setsockopt(fd, Libc.SOL_SOCKET, sndtimeo, tv, 16);
            string req = $"GET {path} HTTP/1.0\r\nHost: {hostname}\r\nUser-Agent: vitals\r\nConnection: close\r\n\r\n";
            if (req.Length > 512) return null;
            try { Sys.WriteAll(fd, req); } catch (ZErr) { return null; }
            int n = 0;
            fixed (byte* p = buf)
            {
                while (n < buf.Length)
                {
                    nint k = Libc.read(fd, p + n, buf.Length - n);
                    if (k <= 0) break;
                    n += (int)k;
                }
            }
            string resp = B.FromBytes(buf, 0, n);
            if (!resp.StartsWith("HTTP/1.", StringComparison.Ordinal) || resp.Length < 12 || resp[9] != '2') return null;
            int hdrEnd = resp.IndexOf("\r\n\r\n", StringComparison.Ordinal);
            if (hdrEnd < 0) return null;
            return resp.Substring(hdrEnd + 4);
        }
        finally { Sys.Close(fd); }
    }

    /// Power in watts from the plug's JSON (number after the kind's key).
    public static double? ParsePower(Kind kind, string body)
    {
        string key = kind switch
        {
            Kind.Shelly => "\"apower\"",
            Kind.Shelly1 => "\"power\"",
            _ => "\"Power\"",
        };
        int at = body.IndexOf(key, StringComparison.Ordinal);
        if (at < 0) return null;
        int i = at + key.Length;
        while (i < body.Length && (body[i] == ' ' || body[i] == ':')) i++;
        int j = i;
        while (j < body.Length && (B.IsDigit(body[j]) || body[j] == '.' || body[j] == '-' || body[j] == 'e' || body[j] == 'E' || body[j] == '+')) j++;
        if (B.ParseF64(body.Substring(i, j - i)) is not double v) return null;
        if (!double.IsFinite(v) || v < 0 || v > 100_000) return null;
        return v;
    }
}
