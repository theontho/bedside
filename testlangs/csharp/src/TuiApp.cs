// tui.zig, App: the TUI state, the daemon connection (or local sampling),
// history and zoom, the main loop, keys and the mouse. Drawing of the
// classic view is in TuiDraw.cs.
using System;
using System.Collections.Generic;
using System.Runtime.InteropServices;
using St = Vitals.Term.Style;
using ZF = Vitals.Z;
using PBox = Vitals.Panels;
using FleetM = Vitals.Fleet;

namespace Vitals;

public static partial class Tui
{
    public sealed unsafe partial class App
    {
        public Config Cfg = null!;
        public Term.Screen Scr = new();
        public Term T = new();
        public Dir Dir = new();
        public Info Info = new();
        public Local? Local;
        public Proto.Conn? Conn;
        public List<Config.Host> Hosts = new();
        public int HostI;
        // history rings
        public Hist HCpu = new();
        public Hist[] HGpu = { new(), new(), new(), new() };
        public Hist HWatts = new();
        public Hist HRam = new();
        public Hist HRx = new();
        public Hist HTx = new();
        // zoom data (bucketed)
        public Mode Mode = Mode.Live;
        public long Offset; // seconds back from now (scrollback)
        public sealed class ZData
        {
            public int N;
            public float[] Cpu = new float[2048];
            public float[][] Gpu = { new float[2048], new float[2048], new float[2048], new float[2048] };
            public float[] Watts = new float[2048];
            public float[] Ram = new float[2048];
            public float[] Rx = new float[2048];
            public float[] Tx = new float[2048];
            public double Kwh;
            public long Start;
            public long End;
            /// at most 8 bytes (Zig's [8]u8); TierLen == Tier.Length
            public string Tier = "";
            public int TierLen;
        }
        public ZData Z = new();
        public bool ZDirty = true;
        public ulong ZLastNs;
        public int ZWidth;
        public long LastT;
        public string StatusMsg = "";
        public int StatusLen;
        public bool ShowJobs;
        /// btop memory box: one graph per kind instead of the stacked one
        public bool MemSplit;
        public Jobsview.View Jobs = new();
        public uint IntervalS = 1;
        public int[] Wake = { -1, -1 };
        public ulong Frames;
        public ulong BytesOut;
        public Layout Layout = new();
        public Style_ Style = Style_.Btop;
        public Tracks Tracks = new();
        /// btop net graph: one scale for download and upload ("sync").
        public bool NetSync;
        /// Single-column (narrow) layout this frame: compact per-core numbers.
        public bool Narrow;
        /// State of hosts switched away from, restored on return within the TTL.
        public HostCache?[] Cache = new HostCache?[MaxCached];
        /// Host whose state is loaded (null before the first connect).
        public int? Loaded;
        public long CacheTtl = 900;
        /// Values for the loaded host have arrived (live frame, prefill, cache
        /// or local sample). Until then panels say loading, never n/a or 0.
        public bool HaveData;
        /// (KeyPend: an escape sequence cut at the end of a read)
        public byte[] KeyPend = new byte[KeyPendMax];
        public int KeyPendLen;
        /// The status line says "reconnected; waiting for data" until a live
        /// frame arrives.
        public bool AwaitLive;
        /// Shown values come from the host cache, saved at this time (0: fresh).
        public long CachedAt;
        /// A connection attempt is in progress (painted as "connecting to …").
        public bool Connecting;
        public ulong ConnectNs;
        // automatic reconnection: when the daemon connection drops, goes silent
        // or cannot be made, retry with backoff (1 s doubling to 10 s); while the
        // local daemon is down, sample locally and keep retrying
        public ulong ReconnectAtNs;
        public ulong BackoffMs;
        public ulong LastFrameNs;
        /// The terminal is set up (connect progress can be painted).
        public bool Tty;
        public bool SlowPainted;
        /// Live frame received while waiting for the prefill result; applied
        /// after the history so it stays in time order.
        public byte[]? PendLive;
        /// Fleet view (f): every host at once over its own connections.
        public Fleet? Fleet;
        public bool ShowFleet;
        /// process and sensors boxes (btop view): answers and key state
        public PBox.State Pv = new();
        /// `o`: the process/sensors boxes off where they are on by default
        /// (wide, narrow, strip) and on where they are off (medium)
        public bool PanelsFlip;
        /// clickable areas of the last frame
        public Hits Hits = new();
        /// host view page taller than the window (narrow btop layouts that
        /// would drop or squeeze boxes): first row shown, the largest first
        /// row (0: the page fits), rows shown
        public int Vscroll;
        public int Vmax;
        public int Vpage;
        /// the tall page is drawn here, then its visible rows are copied
        public Term.Screen Vscr = new();
        /// the process box has rows on screen this frame
        public bool ProcsOnScreen;
        /// a left-button press: a click on release if it did not move, a
        /// drag (touch scrolling) if it did
        public sealed class PressState
        {
            public int X, Y, LastY;
            public bool Moved;
            public long Acc;
            public Act? Target;
        }
        public PressState? Press;
        /// when a lone ESC at the end of a read was held back
        public ulong KeyPendNs;

        public const int MaxCached = 10;
        public sealed class HostCache
        {
            public long Saved;
            public long LastT;
            public uint IntervalS;
            public Dir Dir = null!;
            public Info Info = null!;
            public Tracks Tracks = null!;
            public Hist HCpu = null!;
            public Hist[] HGpu = null!;
            public Hist HWatts = null!;
            public Hist HRam = null!;
            public Hist HRx = null!;
            public Hist HTx = null!;
            public List<byte> Jobs = null!;
        }

        public App() { }
        public App(Config cfg) { Cfg = cfg; }

        void FreeCached(int i) => Cache[i] = null;

        /// Move the loaded host's state (directory, values, info, histories)
        /// into the cache, leaving the app empty.
        void SaveHost()
        {
            if (Loaded is not int i) return;
            Loaded = null;
            if (i >= MaxCached || Dir.Names.Length == 0) return;
            FreeCached(i);
            var info = new Info();
            info.Set(Info.Buf);
            // Zig copies the rings by value: the app keeps its own copies
            // (cleared or overwritten right after by SwitchState)
            Cache[i] = new HostCache
            {
                Saved = Sys.Now(),
                LastT = LastT,
                IntervalS = IntervalS,
                Dir = Dir,
                Info = info,
                Tracks = Tracks,
                HCpu = HCpu.Clone(),
                HGpu = new[] { HGpu[0].Clone(), HGpu[1].Clone(), HGpu[2].Clone(), HGpu[3].Clone() },
                HWatts = HWatts.Clone(),
                HRam = HRam.Clone(),
                HRx = HRx.Clone(),
                HTx = HTx.Clone(),
                Jobs = Jobs.Raw,
            };
            Jobs.Raw = new List<byte>();
            Dir = new Dir();
            Tracks = new Tracks();
        }

        /// Restore host `i` from the cache if it is younger than the TTL;
        /// returns when it was saved (the start of the gap to prefill).
        long? RestoreHost(int i)
        {
            if (i >= MaxCached) return null;
            if (Cache[i] is not HostCache hc) return null;
            if (Sys.Now() - hc.Saved > CacheTtl)
            {
                FreeCached(i);
                return null;
            }
            Dir = hc.Dir;
            Tracks = hc.Tracks;
            Info.Set(hc.Info.Buf);
            LastT = hc.LastT;
            IntervalS = hc.IntervalS;
            HCpu = hc.HCpu;
            HGpu = hc.HGpu;
            HWatts = hc.HWatts;
            HRam = hc.HRam;
            HRx = hc.HRx;
            HTx = hc.HTx;
            long saved = hc.Saved;
            if (hc.Jobs.Count > 0) Jobs.Restore(B.FromBytes(CollectionsMarshal.AsSpan(hc.Jobs)), saved);
            Cache[i] = null;
            return saved;
        }

        /// Cut, not dropped: "cannot connect to …" must show for a long address.
        public void SetStatus(string msg)
        {
            StatusMsg = Sys.FmtCut(StatusMax, msg);
            StatusLen = StatusMsg.Length;
        }

        /// The status line text (Zig: status_msg[0..status_len]).
        public string Status => StatusLen == 0 ? "" : StatusMsg.Substring(0, Math.Min(StatusLen, StatusMsg.Length));

        // ------------------------------------------------------------ connection

        /// Swap the shown state to HostI: save the old host's, then restore the
        /// new one's from the cache (marked cached) or start empty (loading).
        /// Nothing of the previous host stays on screen. Returns the restored
        /// snapshot's time, if any.
        public long? SwitchState()
        {
            SaveHost();
            Jobs.Reset();
            Pv.Reset();
            long? since = RestoreHost(HostI);
            CachedAt = since ?? 0;
            if (since == null)
            {
                HCpu.Clear();
                foreach (var h in HGpu) h.Clear();
                HWatts.Clear();
                HRx.Clear();
                HTx.Clear();
                HRam.Clear();
                Tracks.Clear();
                // a fresh directory comes with the subscription
                Dir.Reset(0);
                Info.Set("");
                LastT = 0;
            }
            Loaded = HostI;
            ZDirty = true;
            HaveData = since != null;
            ConnectNs = Sys.MonoNs();
            SlowPainted = false;
            StatusLen = 0;
            return since;
        }

        public void ConnectHost()
        {
            Conn?.Dispose();
            Conn = null;
            // a retry after a lost or failed connection (the status line says
            // so): keep saying it until data arrives, not a plain "loading…"
            bool retry = StatusLen > 0 && Loaded is int lo && lo == HostI;
            long? since = SwitchState();
            Connecting = true;
            try
            {
                PaintNow();
                var h = Hosts[HostI];
                int fd;
                try { fd = Proto.Connect(h.Addr); }
                catch (ZErr)
                {
                    ulong wait = ScheduleReconnect();
                    if (HostI == 0)
                    {
                        try { StartLocal(); } catch (ZErr) { } catch (System.IO.IOException) { }
                        SetStatus("no daemon on " + (Privacy >= 1 ? "this host" : h.Addr) + ": sampling locally, retrying in " + ZF.D(wait) + "s");
                    }
                    else
                    {
                        if (Privacy >= 1) SetStatus("cannot connect to " + HostName() + "; retrying in " + ZF.D(wait) + "s (r now)");
                        else SetStatus("cannot connect to " + h.Name + " (" + h.Addr + "); retrying in " + ZF.D(wait) + "s (r now)");
                        if (!HaveData)
                        {
                            Info.Set("");
                            Dir.Reset(0);
                        }
                    }
                    return;
                }
                ReconnectAtNs = 0;
                BackoffMs = 0;
                LastFrameNs = Sys.MonoNs();
                StopLocal();
                Conn = new Proto.Conn(fd);
                var b = new Codec.Buf();
                int at = Proto.Begin(b, (byte)'i');
                Proto.End(b, at);
                at = Proto.Begin(b, (byte)'s');
                Proto.End(b, at);
                try { Conn.Send(b.RO()); } catch (ZErr) { }
                StatusLen = 0;
                AwaitLive = retry;
                if (retry) SetStatus("reconnected; waiting for data from " + HostName() + B.U("…"));
                PendLive = null;
                Connecting = false;
                PaintNow();
                Prefill(since);
                if (PendLive is byte[] pl)
                {
                    try { OnLive(pl); } catch (ZErr) { }
                    PendLive = null;
                }
            }
            finally { Connecting = false; }
        }

        /// Arm the next reconnection attempt; returns the wait in seconds.
        ulong ScheduleReconnect()
        {
            BackoffMs = BackoffMs == 0 ? 1000 : Math.Min(BackoffMs * 2, 10_000);
            ReconnectAtNs = Sys.MonoNs() + BackoffMs * 1_000_000;
            return BackoffMs / 1000;
        }

        public void ConnLost(string why)
        {
            Conn?.Dispose();
            Conn = null;
            ulong wait = ScheduleReconnect();
            SetStatus("daemon connection " + why + "; reconnecting in " + ZF.D(wait) + "s (r now)");
        }

        void StartLocal()
        {
            if (Local != null) return;
            var l = new Local();
            l.Reg = new Series.Registry();
            l.Col = Collector.Create(l.Reg);
            l.Sample = new Series.Sample();
            l.Procs = new Procs.Scanner();
            l.ProcsW = new Procs.PowerMean();
            Local = l;
            IntervalS = Cfg.Interval;
            var ib = new Codec.Buf();
            ib.Text(Cap(256, "host=" + Sys.Hostname() + "\nsource=local\n", ""));
            l.Sample.Reset(l.Reg.Count(), Sys.Now());
            l.Col.Sample(l.Sample);
            l.Col.Info(ib);
            ib.Text("procs=" + l.Procs.KeysText() + "\n");
            if (Cfg.PricePerKwh is double p) ib.Text(Cap(256, "price_per_kwh=" + ZF.D(p) + "\ncurrency=" + Cfg.Currency + "\n", ""));
            ib.Text("baseline_watts=" + ZF.D(Cfg.BaselineWatts) + "\npsu_efficiency=" + ZF.D(Cfg.PsuEfficiency) + "\n");
            Info.Set(ib.ToString());
        }

        void StopLocal()
        {
            if (Local is not Local l) return;
            l.Col.Dispose();
            l.Procs.Dispose();
            Local = null;
        }

        void LocalSample()
        {
            if (Local is not Local l) return;
            l.Sample.Reset(l.Reg.Count(), Sys.Now());
            try { l.Col.Sample(l.Sample); } catch (ZErr) { return; }
            if (Dir.Names.Length != l.Reg.Count())
            {
                Dir.Reset(l.Reg.Count());
                for (int i = 0; i < l.Reg.List.Count; i++) Dir.Set(i, l.Reg.List[i].Name, l.Reg.List[i].Scale);
                Tracks.Sync(Dir.Names);
            }
            var vals = l.Sample.Items;
            for (int i = 0; i < vals.Length; i++) if (i < Dir.Vals.Length) Dir.Vals[i] = vals[i];
            HaveData = true;
            LastT = l.Sample.T;
            PushHist();
            LocalPanels();
        }

        /// Standalone mode: the process and sensors boxes from in-process readers.
        void LocalPanels()
        {
            if (Local is not Local l) return;
            if (!Pv.WantProcs && !Pv.WantSensors) return;
            double? cpuW = Dir.Get("p.pkg") ?? Dir.Get("p.apu.cpu");
            if (Pv.WantProcs) l.ProcsW.Add(cpuW);
            Pv.LocalRefresh(l.Procs, l.ProcsW, l.Col, l.Sample, cpuW);
        }

        /// Which boxes the btop layout has for this host.
        public Btop.Opts BoxOpts(bool hasPower) =>
            new Btop.Opts { HasPower = hasPower, Procs = PBox.SupportsProcs(Info), Sensors = PBox.SupportsSensors(Info), Flip = PanelsFlip };

        /// Load history for every graphed series (the whole ring, or only the gap
        /// since `since` for a host restored from the cache), then seed values
        /// still missing from the newest bucket so bars show numbers at once.
        void Prefill(long? since)
        {
            if (Conn is not Proto.Conn cn) return;
            // Wait for info, then the series directory; frames that arrive in the
            // meantime are handled, not dropped (proto.Conn.await discards them).
            try
            {
                byte[] info = AwaitFrame((byte)'I', 3000);
                Info.Set(B.FromBytes(info));
                IntervalS = (uint)Sys.ClampUsize(Info.Num("interval") ?? 1, 3600);
                if (IntervalS == 0) IntervalS = 1;
                if (Dir.Names.Length == 0)
                {
                    byte[] dir = AwaitFrame((byte)'D', 3000);
                    OnDirectory(dir);
                }
                var names = GraphNames();
                long now = Sys.Now();
                long iv = IntervalS;
                long start = now - HIST * iv;
                if (since is long s0)
                {
                    if (now - s0 < iv) return;
                    start = Math.Max(start, s0);
                }
                var b = new Codec.Buf();
                Proto.EncodeQuery(b, start, now, (uint)iv, names);
                cn.Send(b.RO());
                byte[] payload = AwaitFrame((byte)'R', 5000);
                var f = Proto.DecodeResult(payload);
                for (int i = 0; i < f.Nb; i++)
                {
                    var look = new RLook(f, i);
                    var d = Derive(look);
                    PushDerived(d);
                    Tracks.Push(look);
                }
                for (int di = 0; di < Dir.Names.Length; di++)
                {
                    if (Dir.Vals[di] != Series.MISSING) continue;
                    var sr = f.Find(Dir.Names[di]);
                    if (sr == null) continue;
                    long k = f.Nb;
                    while (k > 0)
                    {
                        k -= 1;
                        var bk = sr.B[k];
                        if (bk.N == 0) continue;
                        double v = (double)bk.Avg / (double)sr.Scale;
                        Dir.Vals[di] = Sys.SatI64(ZF.Round(v * (double)Dir.Scales[di]));
                        HaveData = true;
                        break;
                    }
                }
            }
            catch (ZErr) { }
        }

        /// Wait for one frame of type `want` and return a copy of its payload.
        /// Directory, info and jobs frames received meanwhile are applied; live
        /// samples are skipped so history pushed afterwards stays in time order.
        byte[] AwaitFrame(byte want, int timeoutMs)
        {
            if (Conn is not Proto.Conn cn) throw new ZErr("Closed");
            while (true)
            {
                while (cn.Poll() is Proto.Frame fr)
                {
                    if (fr.Ty == want) return fr.Copy();
                    switch (fr.Ty)
                    {
                        case (byte)'D': try { OnDirectory(fr.Copy()); } catch (ZErr) { } break;
                        case (byte)'I': Info.Set(fr.PayloadStr()); break;
                        case (byte)'J': Jobs.OnJobs(fr.PayloadStr()); break;
                        case (byte)'L': PendLive = fr.Copy(); break;
                        case (byte)'E': throw new ZErr("ServerError");
                        default: break;
                    }
                }
                if (!cn.Fill(timeoutMs)) throw new ZErr("Closed");
            }
        }

        /// Process every buffered frame from the daemon (directory, live, results).
        public void DrainFrames()
        {
            if (Conn is not Proto.Conn cn) return;
            while (true)
            {
                Proto.Frame? f;
                try { f = cn.Poll(); } catch (ZErr) { f = null; }
                if (f is not Proto.Frame fr) break;
                switch (fr.Ty)
                {
                    case (byte)'D': try { OnDirectory(fr.Copy()); } catch (ZErr) { } break;
                    case (byte)'L': try { OnLive(fr.Copy()); } catch (ZErr) { } break;
                    case (byte)'I': Info.Set(fr.PayloadStr()); break;
                    case (byte)'J': Jobs.OnJobs(fr.PayloadStr()); break;
                    case (byte)'R': OnResult(fr.Copy()); break;
                    case (byte)'P': Pv.OnProcs(fr.PayloadStr()); break;
                    case (byte)'N': Pv.OnSensors(fr.PayloadStr()); break;
                    default: break;
                }
            }
        }

        public void OnDirectory(byte[] p)
        {
            var r = new Codec.Reader(p);
            r.U32();
            int n = r.U16();
            // the same directory again (resubscribe, restored host): keep values
            if (n == Dir.Names.Length && n > 0)
            {
                var r2 = r;
                bool same = true;
                try
                {
                    for (int i = 0; i < n; i++)
                    {
                        string name = Proto.ReadStr16(ref r2);
                        uint scale = r2.U32();
                        if (name != Dir.Names[i] || (scale == 0 ? 1 : scale) != Dir.Scales[i])
                        {
                            same = false;
                            break;
                        }
                    }
                }
                catch (ZErr) { same = false; }
                if (same)
                {
                    Tracks.Sync(Dir.Names);
                    return;
                }
            }
            Dir.Reset(n);
            for (int i = 0; i < n; i++)
            {
                try
                {
                    string name = Proto.ReadStr16(ref r);
                    uint scale = r.U32();
                    Dir.Set(i, name, scale);
                }
                catch (ZErr)
                {
                    Dir.Keep(i);
                    throw;
                }
            }
            Tracks.Sync(Dir.Names);
        }

        public void OnLive(byte[] p)
        {
            var r = new Codec.Reader(p);
            long t = r.I64();
            int n = r.U16();
            for (int i = 0; i < n; i++)
            {
                int v = r.I32();
                if (i < Dir.Vals.Length) Dir.Vals[i] = v == Proto.NONE ? Series.MISSING : v;
            }
            LastT = t;
            HaveData = true;
            CachedAt = 0;
            if (AwaitLive)
            {
                AwaitLive = false;
                StatusLen = 0;
            }
            PushHist();
        }

        void PushHist()
        {
            var d = Derive(Dir);
            PushDerived(d);
            Tracks.Push(Dir);
        }

        void PushDerived(Derived d)
        {
            HCpu.Push(d.Cpu);
            for (int i = 0; i < MaxGpus; i++) HGpu[i].Push(d.Gpu[i]);
            HWatts.Push(d.Watts);
            HRam.Push(d.Ram);
            HRx.Push(d.Rx);
            HTx.Push(d.Tx);
        }

        // ------------------------------------------------------------ derivations

        public int Gpus(GpuDesc[] output) => GpusOf(Info, output);

        public static int GpusOf(Info info, GpuDesc[] output)
        {
            int n = 0;
            foreach (var line in info.Iter())
            {
                if (!line.StartsWith("gpu.", StringComparison.Ordinal)) continue;
                int eq = line.IndexOf('=');
                if (eq < 0) continue;
                if (n == output.Length) break;
                if (eq <= 4) continue; // "gpu.=x": no prefix
                string pre = line.Substring(4, eq - 4);
                string pfx = pre.Length <= 8 ? pre : pre.Substring(0, 8);
                output[n] = new GpuDesc
                {
                    Kind = pre[0] == 'g' ? GpuKind.Nvidia : pre[0] == 'a' ? GpuKind.Amd : GpuKind.Apple,
                    Name = line.Substring(eq + 1),
                    Prefix = pfx,
                    Plen = pfx.Length,
                };
                n += 1;
            }
            return n;
        }

        public string IfaceKind(string name)
        {
            string key = "if." + name;
            if (key.Length > 64) return "";
            return Info.Get(key) ?? "";
        }

        static readonly string[] fixedGraph = { "cpu", "mem.used", "mem.total", "p.pkg", "p.core", "p.apu", "p.apu.cpu", "p.apu.soc", "p.apu.gfx", "p.sys", "p.cpu", "p.gpu", "p.ane", "p.dram", "p.display", "p.wall" };

        /// Names of the underlying series needed for graphs (for history queries).
        List<string> GraphNames()
        {
            const int cap = 512;
            var buf = new List<string>(fixedGraph);
            foreach (var name in Dir.Names)
            {
                if (buf.Count + 1 >= cap) break;
                bool isGpu = name.Length > 2 && (name[0] == 'g' || name[0] == 'a' || name[0] == 'm') && B.IsDigit(name[1]) &&
                    (name.EndsWith(".u", StringComparison.Ordinal) || name.EndsWith(".pw", StringComparison.Ordinal));
                bool isNet = name.StartsWith("n.", StringComparison.Ordinal) &&
                    (name.EndsWith(".rx", StringComparison.Ordinal) || name.EndsWith(".tx", StringComparison.Ordinal));
                if (isGpu || isNet) buf.Add(name);
            }
            foreach (var name in Tracks.Names)
            {
                if (buf.Count >= cap) break;
                buf.Add(name);
            }
            return buf;
        }

        /// Compute Derived from a lookup (current values or one history bucket).
        public Derived Derive(ILook look)
        {
            var d = new Derived { Cpu = look.Get("cpu") };
            if (look.Get("mem.used") is double u && look.Get("mem.total") is double t && t > 0) d.Ram = 100 * u / t;
            var gd = new GpuDesc[MaxGpus];
            int ng = Gpus(gd);
            for (int i = 0; i < ng; i++) d.Gpu[i] = look.Get(gd[i].Prefix + ".u");
            d.Watts = Power(look).Total;
            double rx = 0, tx = 0;
            bool any = false;
            foreach (var name in Dir.Names)
            {
                if (!name.StartsWith("n.", StringComparison.Ordinal)) continue;
                bool isRx = name.EndsWith(".rx", StringComparison.Ordinal);
                if ((!isRx && !name.EndsWith(".tx", StringComparison.Ordinal)) || name.Length < 5) continue;
                string ifname = name.Substring(2, name.Length - 5);
                string kind = IfaceKind(ifname);
                if (kind != "ether" && kind != "wifi") continue;
                if (look.Get(name) is not double v) continue;
                any = true;
                if (isRx) rx += v * 1024;
                else tx += v * 1024;
            }
            if (any)
            {
                d.Rx = rx;
                d.Tx = tx;
            }
            return d;
        }

        public Power Power(ILook look) => PowerOf(Info, look);
        public Derived Derive(Func<string, double?> look) => Derive(new FnLook(look));

        public static Power PowerOf(Info info, Func<string, double?> look) => PowerOf(info, new FnLook(look));

        /// Power breakdown from a host's info and a value lookup (the fleet view
        /// keeps one Info and Dir per host).
        public static Power PowerOf(Info info, ILook look)
        {
            var p = new Power();
            if (look.Get("p.sys") is double sysw)
            {
                // macOS: whole-machine from the battery controller
                p.Add("CPU", look.Get("p.cpu"), null);
                p.Add("GPU", look.Get("p.gpu"), null);
                if (look.Get("p.ane") is double a && a > 0.05) p.Add("ANE", a, null);
                if (look.Get("p.dram") is double dr) p.Add("DRAM", dr, null);
                if (look.Get("p.display") is double di && di > 0.05) p.Add("Display", di, null);
                double known = 0;
                for (int i = 0; i < p.N; i++) known += p.Parts[i].W ?? 0;
                if (sysw - known > 0.05) p.Add("Other", sysw - known, null);
                p.Total = sysw;
                p.Label = "whole Mac";
                return p;
            }
            if (look.Get("p.apu") is double apu)
            {
                double? gfx = look.Get("p.apu.gfx");
                p.Add("CPU", look.Get("p.apu.cpu"), null);
                if (gfx is double g)
                {
                    p.Add("GPU", g, null);
                    p.Add("SoC", look.Get("p.apu.soc"), null);
                }
                else p.Add("GPU+SoC", look.Get("p.apu.soc"), null);
                p.Total = apu;
                p.Label = "chip";
                return p;
            }
            if (look.Get("p.cpu") is double cpuw)
            {
                p.Add("CPU", cpuw, null);
                p.Add("GPU", look.Get("p.gpu"), null);
                p.Total = cpuw + (look.Get("p.gpu") ?? 0) + (look.Get("p.ane") ?? 0);
                p.Label = "chip";
                return p;
            }
            double? pkg = look.Get("p.pkg");
            p.Add("CPU", pkg, null);
            double gsum = 0;
            int ng = 0;
            var gd = new GpuDesc[MaxGpus];
            int n = GpusOf(info, gd);
            for (int i = 0; i < n; i++)
            {
                double? w = look.Get(gd[i].Prefix + ".pw");
                double? lim = look.Get(gd[i].Prefix + ".pl");
                p.Add("GPU", w, lim);
                if (w is double x)
                {
                    gsum += x;
                    ng += 1;
                }
            }
            if (pkg != null && ng > 0)
            {
                p.Total = pkg.Value + gsum;
                p.Label = "CPU+GPU";
            }
            else if (ng > 0)
            {
                p.Total = gsum;
                p.Label = "GPU only";
                p.Note = info.Get("note.rapl") ?? "CPU power: RAPL is root-only (install vitals-rapl)";
            }
            else if (pkg is double x)
            {
                p.Total = x;
                p.Label = "CPU";
            }
            return p;
        }

        // ------------------------------------------------------------ zoom queries

        void RefreshZoom(int width)
        {
            ZDirty = false;
            ZLastNs = Sys.MonoNs();
            ZWidth = width;
            if (Conn is not Proto.Conn cn)
            {
                Z.N = 0;
                SetStatus("history needs the daemon (vitals daemon)");
                return;
            }
            long span = ModeSpan[(int)Mode];
            long end = Sys.Now() - Offset;
            long start = end - span;
            // braille graphs show two samples per cell
            int want = Style == Style_.Btop ? 2 * Scr.W : width;
            int nb = Math.Max(Math.Min(want, Z.Cpu.Length), 8);
            uint step = (uint)Math.Max(ZF.DivFloor(span, nb), 1);
            var names = GraphNames();
            var b = new Codec.Buf();
            Proto.EncodeQuery(b, start, end, step, names);
            try { cn.Send(b.RO()); } catch (ZErr) { }
            // the answer arrives through DrainFrames -> OnResult
        }

        void OnResult(byte[] payload)
        {
            Proto.RFrame f;
            try { f = Proto.DecodeResult(payload); } catch (ZErr) { return; }
            int n = (int)Math.Min(f.Nb, (uint)Z.Cpu.Length);
            Z.N = n;
            Z.Start = f.Start;
            Z.End = ZF.SatAdd(f.Start, ZF.SatMul((long)f.Nb, (long)f.Step));
            Z.Tier = f.Tier.Length <= 8 ? f.Tier : f.Tier.Substring(0, 8);
            Z.TierLen = Z.Tier.Length;
            double kwh = 0;
            for (int i = 0; i < n; i++)
            {
                var look = new RLook(f, i);
                var d = Derive(look);
                Z.Cpu[i] = d.Cpu is double c ? (float)c : float.NaN;
                for (int g = 0; g < MaxGpus; g++) Z.Gpu[g][i] = d.Gpu[g] is double x ? (float)x : float.NaN;
                Z.Watts[i] = d.Watts is double w0 ? (float)w0 : float.NaN;
                Z.Rx[i] = d.Rx is double rx ? (float)rx : float.NaN;
                Z.Tx[i] = d.Tx is double tx ? (float)tx : float.NaN;
                Z.Ram[i] = d.Ram is double ram ? (float)ram : float.NaN;
                if (d.Watts is double w) kwh += w * (double)f.Step / 3.6e6;
            }
            Z.Kwh = kwh;
            for (int k = 0; k < Tracks.Names.Count; k++)
            {
                Tracks.Z[k] = Array.Empty<float>();
                var sr = f.Find(Tracks.Names[k]);
                if (sr == null) continue;
                var output = new float[n];
                for (int i = 0; i < n; i++)
                {
                    var bk = sr.B[i];
                    output[i] = bk.N == 0 ? float.NaN : (float)((double)bk.Avg / (double)(sr.Scale == 0 ? 1 : sr.Scale));
                }
                Tracks.Z[k] = output;
            }
        }

        // ------------------------------------------------------------ main loop

        /// Draw and flush now (connect progress, before the event loop runs).
        void PaintNow()
        {
            if (!Tty) return;
            var sz = T.Size();
            int w = sz[0], h = sz[1];
            if (w != Scr.W || h != Scr.H) Scr.Resize(w, h);
            Draw();
            BytesOut += (ulong)Scr.Flush(T.FdOut);
        }

        /// What panels show while the loaded host has no data yet, or null.
        public string? LoadingMsg()
        {
            if (HaveData || Local != null) return null;
            string host = Masked(1, "host ", HostI + 1, Hosts[HostI].Name, 24);
            if (Connecting) return Cap(96, "connecting to " + host + B.U("…"), B.U("connecting…"));
            if (Conn == null) return null; // failed: the status line explains
            if (ZF.SatSubU(Sys.MonoNs(), ConnectNs) > 10UL * 1_000_000_000)
                return Cap(96, "still waiting for data from " + host + B.U("…"), B.U("still waiting…"));
            return B.U("loading…");
        }

        public void Run()
        {
            T.Enter();
            Tty = true;
            ActiveTerm = T;
            try { RunLoop(); }
            finally
            {
                ActiveTerm = null;
                lock (termLock) T.Leave();
                UninstallSignals();
            }
        }

        void RunLoop()
        {
            int* wfds = stackalloc int[2];
            if (Libc.pipe(wfds) == 0)
            {
                Wake[0] = wfds[0];
                Wake[1] = wfds[1];
                WakeFd = Wake[1];
                int fl = Libc.fcntl(Wake[1], Libc.F_GETFL, 0);
                Libc.fcntl(Wake[1], Libc.F_SETFL, fl | Libc.O_NONBLOCK);
            }
            int keysFd = 0;
            if (Sys.IsWindows)
            {
                int* kfds = stackalloc int[2];
                if (Libc.pipe(kfds) == 0)
                {
                    keysFd = kfds[0];
                    Win.Console.SpawnReader(kfds[1], Wake[1]);
                }
            }
            InstallSignals();
            ConnectHost();
            ulong nextLocalNs = Sys.MonoNs() + 300UL * 1_000_000;
            bool dirty = true;
            long lastAgeS = 0;
            var pfds = new PollFd[3 + FleetM.MaxHosts];
            var kb = new byte[ReadMax];
            var wb = new byte[64];
            try
            {
            while (!QuitFlag)
            {
                var ssz = T.Size();
                int sw = ssz[0], sh = ssz[1];
                if (sw != Scr.W || sh != Scr.H)
                {
                    Scr.Resize(sw, sh);
                    dirty = true;
                    if (Mode != Mode.Live) ZDirty = true;
                }
                if (Mode != Mode.Live && (ZDirty || Sys.MonoNs() - ZLastNs > 30UL * 1_000_000_000)) RefreshZoom(GraphWidth());
                if (!HaveData && Conn != null && !SlowPainted && ZF.SatSubU(Sys.MonoNs(), ConnectNs) > 10UL * 1_000_000_000)
                {
                    SlowPainted = true; // "still waiting for data from …"
                    dirty = true;
                }
                if ((CachedAt != 0 || Jobs.CachedAt != 0 || ShowFleet) && Sys.Now() != lastAgeS)
                {
                    lastAgeS = Sys.Now(); // the "cached Ns ago" label ticks
                    dirty = true;
                }
                if (RedrawAll)
                {
                    // back from ^Z: the terminal was in another state meanwhile
                    RedrawAll = false;
                    Scr.Full = true;
                    dirty = true;
                }
                if (dirty)
                {
                    Draw();
                    lock (termLock) BytesOut += (ulong)Scr.Flush(T.FdOut);
                    Frames += 1;
                    dirty = false;
                }
                // ask for what the frame just drawn shows (the drawing decides
                // which boxes are on screen) before waiting: right after connecting
                // the daemon's cached process scan and sensors then arrive at
                // once instead of after the next live sample, up to a second later
                if (ShowJobs && Conn != null) Jobs.MaybeRequest(Conn);
                if (!ShowJobs && !ShowFleet && Conn != null) Pv.MaybeRequest(Conn, Info, IntervalS);
                // stdin, wake pipe, the main connection (fd -1 when there is
                // none: poll skips it), then the fleet view's connections
                int np = 0;
                pfds[np++] = new PollFd { fd = keysFd, events = Libc.POLLIN };
                pfds[np++] = new PollFd { fd = Wake[0], events = Libc.POLLIN };
                pfds[np++] = new PollFd { fd = Conn != null ? Conn.Fd : -1, events = Libc.POLLIN };
                if (Fleet is FleetM f0) np += f0.Fds(pfds.AsSpan(3));
                int timeout = 1000;
                if (Fleet is FleetM f1) timeout = Math.Min(timeout, f1.TimeoutMs());
                if (Local != null)
                {
                    ulong now = Sys.MonoNs();
                    timeout = nextLocalNs > now ? (int)((nextLocalNs - now) / 1_000_000 + 1) : 0;
                }
                if (ReconnectAtNs != 0)
                {
                    ulong now = Sys.MonoNs();
                    int until = ReconnectAtNs > now ? (int)((ReconnectAtNs - now) / 1_000_000 + 1) : 0;
                    timeout = Math.Min(timeout, until);
                }
                fixed (PollFd* pp = pfds) Libc.poll(pp, (nuint)np, timeout);
                // the terminal went away (hangup, closed or invalid fd): leave
                // instead of spinning on a poll that returns at once
                if ((pfds[0].revents & (Libc.POLLHUP | Libc.POLLERR | Libc.POLLNVAL)) != 0 && (pfds[0].revents & Libc.POLLIN) == 0) break;
                if ((pfds[0].revents & Libc.POLLIN) != 0)
                {
                    nint n;
                    fixed (byte* p = kb) n = Libc.read(keysFd, p, kb.Length);
                    if (n < 0 && Libc.Errno == Libc.EINTR) continue; // ^Z and back, a resize
                    if (n <= 0) break;
                    if (OnKeys(kb.AsSpan(0, (int)n))) dirty = true;
                }
                if ((pfds[1].revents & Libc.POLLIN) != 0)
                {
                    fixed (byte* p = wb) Libc.read(Wake[0], p, wb.Length);
                    dirty = true;
                }
                if (Fleet is FleetM f2)
                {
                    if (f2.Handle(pfds.AsSpan(3, np - 3)) && ShowFleet) dirty = true;
                    if (f2.Tick() && ShowFleet) dirty = true;
                }
                if (Conn != null && Conn.Broken)
                {
                    ConnLost("closed");
                    dirty = true;
                }
                if (Conn != null && (pfds[2].revents & (Libc.POLLIN | Libc.POLLHUP)) != 0)
                {
                    var cn = Conn;
                    // timeout/interrupt: nothing new yet, the liveness check decides
                    try
                    {
                        if (!cn.Fill(0)) ConnLost("closed");
                        else
                        {
                            LastFrameNs = Sys.MonoNs();
                            DrainFrames();
                        }
                    }
                    catch (ZErr) { }
                    dirty = true;
                }
                // a connection that silently died (network change, sleep) sends
                // nothing: live frames arrive every interval, so give up after 3
                // intervals or 10 s, whichever is longer
                if (Conn != null)
                {
                    ulong quiet = Math.Max(3UL * IntervalS * 1_000_000_000, 10UL * 1_000_000_000);
                    if (ZF.SatSubU(Sys.MonoNs(), LastFrameNs) > quiet)
                    {
                        ConnLost("went silent");
                        dirty = true;
                    }
                }
                if (ReconnectAtNs != 0 && Sys.MonoNs() >= ReconnectAtNs)
                {
                    ReconnectAtNs = 0;
                    ConnectHost();
                    dirty = true;
                }
                if (Local != null && Sys.MonoNs() >= nextLocalNs)
                {
                    LocalSample();
                    nextLocalNs = Sys.MonoNs() + (ulong)IntervalS * 1_000_000_000;
                    dirty = true;
                }
            }
            }
            finally
            {
                if (keysFd > 0) Sys.Close(keysFd);
            }
        }

        int GraphWidth()
        {
            int cols = Scr.W;
            if (cols < 84) return Math.Min(cols, 72);
            return (cols - 3) / 2;
        }

        public bool OnKeys(string keys) => OnKeys(B.ToBytes(keys));

        /// Returns true when the screen needs a redraw.
        public bool OnKeys(ReadOnlySpan<byte> keysIn)
        {
            // a sequence cut by the previous read comes first
            ReadOnlySpan<byte> keys = keysIn;
            // a lone ESC held from a read long ago was typed: drop it, so the
            // next key is not read as alt+key
            if (KeyPendLen == 1 && ZF.SatSubU(Sys.MonoNs(), KeyPendNs) > EscJoinNs) KeyPendLen = 0;
            if (KeyPendLen > 0)
            {
                var jb = new byte[KeyPendMax + ReadMax];
                int n = Math.Min(keysIn.Length, jb.Length - KeyPendLen);
                KeyPend.AsSpan(0, KeyPendLen).CopyTo(jb);
                keysIn.Slice(0, n).CopyTo(jb.AsSpan(KeyPendLen));
                keys = jb.AsSpan(0, KeyPendLen + n);
                KeyPendLen = 0;
            }
            int i = 0;
            bool changed = false;
            while (i < keys.Length)
            {
                // a read that ends in ESC may have cut a sequence (a burst of
                // wheel reports): keep the ESC for the next read, which joins
                // it if it comes at once (a typed ESC does nothing either way)
                if (keys[i] == 0x1b && i + 1 == keys.Length)
                {
                    KeyPend[0] = 0x1b;
                    KeyPendLen = 1;
                    KeyPendNs = Sys.MonoNs();
                    break;
                }
                var pk = ParseKey(keys.Slice(i));
                byte k;
                switch (pk.Key.Kind)
                {
                    case Key.Tag.Byte: k = pk.Key.Byte; break;
                    case Key.Tag.Mouse:
                        i += pk.Len;
                        if (OnMouse(pk.Key.Mouse)) changed = true;
                        continue;
                    case Key.Tag.Incomplete:
                        // wait for the rest (terminals write a sequence at once,
                        // so this is a read boundary, not a typed ESC)
                        if (pk.Len <= KeyPendMax)
                        {
                            keys.Slice(i, pk.Len).CopyTo(KeyPend);
                            KeyPendLen = pk.Len;
                        }
                        goto done;
                    case Key.Tag.Ignored:
                        i += pk.Len;
                        continue;
                    default: // csi, ss3
                        i += pk.Len;
                        if (OnSequence(pk.Key)) changed = true;
                        continue;
                }
                i += pk.Len;
                // process box sort keys (only those the host offers, only while shown)
                if (Pv.WantProcs && !ShowJobs && !ShowFleet && Pv.OnKey(k, Info))
                {
                    changed = true;
                    continue;
                }
                switch (k)
                {
                    case (byte)'q': case (byte)'Q': case 3: QuitFlag = true; break;
                    case (byte)'\t': NextHost(); break;
                    // + zooms in (shorter span), - zooms out (longer span)
                    case (byte)'+': case (byte)'=': case (byte)'z': Zoom(-1); break;
                    case (byte)'-': case (byte)'_': case (byte)'Z': Zoom(1); break;
                    case (byte)'h': Scroll(1); break;
                    case (byte)'l': Scroll(-1); break;
                    case (byte)'L': case (byte)'g':
                        Mode = Mode.Live;
                        Offset = 0;
                        break;
                    case (byte)'j': case (byte)'J':
                        ShowJobs = !ShowJobs;
                        Jobs.LastReqNs = 0;
                        break;
                    case (byte)'r':
                        BackoffMs = 0;
                        ReconnectAtNs = 0;
                        ConnectHost();
                        break;
                    case (byte)'b': case (byte)'B':
                        Style = Style == Style_.Classic ? Style_.Btop : Style_.Classic;
                        Layout.Valid = false;
                        if (Mode != Mode.Live) ZDirty = true;
                        break;
                    case (byte)'s': case (byte)'S': NetSync = !NetSync; break;
                    case (byte)'o': case (byte)'O':
                        if (Style != Style_.Btop || !PanelsAvail()) continue;
                        PanelsFlip = !PanelsFlip;
                        Pv.Scroll = 0;
                        break;
                    case (byte)'f': case (byte)'F': ToggleFleet(); break;
                    case (byte)'p': case (byte)'P':
                        Privacy = (byte)((Privacy + 1) % 3);
                        Layout.Valid = false;
                        break;
                    case >= (byte)'1' and <= (byte)'9':
                        {
                            int idx = k - '1';
                            // in the fleet view a number opens that host
                            if (ShowFleet && idx < Hosts.Count) ToggleFleet();
                            if (idx < Hosts.Count && idx != HostI)
                            {
                                HostI = idx;
                                ConnectHost();
                            }
                            break;
                        }
                    default: continue;
                }
                changed = true;
            }
        done:
            return changed;
        }

        /// Arrows, shift-tab, page keys and Home/End; every other complete
        /// sequence (F1, F2, modified arrows, ...) is ignored rather than read
        /// as its bytes.
        bool OnSequence(Key key)
        {
            byte a;
            string pars;
            if (key.Kind == Key.Tag.Csi)
            {
                a = key.Final;
                pars = key.Params;
            }
            else if (key.Kind == Key.Tag.Ss3)
            {
                a = key.Ss3; // application cursor keys: ESC O C
                pars = "";
            }
            else return false;
            if (pars.Length == 0)
            {
                switch (a)
                {
                    case (byte)'D': Scroll(1); break;
                    case (byte)'C': Scroll(-1); break;
                    case (byte)'Z':
                        if (key.Kind == Key.Tag.Csi) PrevHost();
                        else return false;
                        break;
                    case (byte)'A': return Nav(Tui.Nav.Up, false);
                    case (byte)'B': return Nav(Tui.Nav.Down, false);
                    case (byte)'H': return Nav(Tui.Nav.Home, true);
                    case (byte)'F': return Nav(Tui.Nav.End, true);
                    default: return false;
                }
                return true;
            }
            if (key.Kind != Key.Tag.Csi) return false;
            // shift+arrows and shift+PgUp/PgDn: the page, never the process list
            if (pars == "1;2" && (a == 'A' || a == 'B')) return Nav(a == 'A' ? Tui.Nav.Up : Tui.Nav.Down, true);
            if (a != '~') return false;
            if (pars == "5") return Nav(Tui.Nav.PageUp, false);
            if (pars == "6") return Nav(Tui.Nav.PageDown, false);
            if (pars == "5;2") return Nav(Tui.Nav.PageUp, true);
            if (pars == "6;2") return Nav(Tui.Nav.PageDown, true);
            if (pars == "1" || pars == "7") return Nav(Tui.Nav.Home, true);
            if (pars == "4" || pars == "8") return Nav(Tui.Nav.End, true);
            return false;
        }

        /// Scrolling by keys, wheel, swipe or a "more" count. The fleet view
        /// scrolls by card rows. The host view: the process list when its box
        /// is on screen (unless `page`), else the page when it is taller than
        /// the window; at either end of the list, the page goes on (as nested
        /// scroll areas do in a browser). True when something moved.
        public bool Nav(Tui.Nav n, bool page)
        {
            if (ShowJobs) return false;
            if (ShowFleet)
            {
                if (Fleet is not FleetM f) return false;
                var g = f.Grid_;
                if (!g.Scrolls()) return false;
                int fstep = n switch
                {
                    Tui.Nav.Up or Tui.Nav.Down => 1,
                    Tui.Nav.PageUp or Tui.Nav.PageDown => Math.Max(g.Vis, 2) - 1,
                    _ => g.Rows,
                };
                int fold = f.Scroll;
                f.Scroll = n switch
                {
                    Tui.Nav.Up or Tui.Nav.PageUp or Tui.Nav.Home => Math.Max(f.Scroll - fstep, 0),
                    _ => Math.Min(f.Scroll + fstep, g.MaxFirst()),
                };
                return f.Scroll != fold;
            }
            if (!page && Pv.WantProcs && ProcsOnScreen && n != Tui.Nav.Home && n != Tui.Nav.End)
            {
                int before = Pv.Scroll;
                int pstep = n == Tui.Nav.Up || n == Tui.Nav.Down ? 1 : Math.Max(Pv.Visible, 2) - 1;
                Pv.ScrollBy(n == Tui.Nav.Up || n == Tui.Nav.PageUp ? -pstep : pstep);
                if (Pv.Scroll != before || Vmax == 0) return true;
            }
            if (Vmax == 0) return false;
            int step = n switch
            {
                Tui.Nav.Up or Tui.Nav.Down => 1,
                Tui.Nav.PageUp or Tui.Nav.PageDown => Math.Max(Vpage, 2) - 1,
                _ => Vmax,
            };
            int old = Vscroll;
            Vscroll = n switch
            {
                Tui.Nav.Up or Tui.Nav.PageUp or Tui.Nav.Home => Math.Max(Vscroll - step, 0),
                _ => Math.Min(Vscroll + step, Vmax),
            };
            return Vscroll != old;
        }

        /// Wheel (and phone swipes, which arrive as wheel events): over the
        /// process list it scrolls the list, elsewhere the page or the fleet.
        /// A left click acts on release where it was pressed; a press that
        /// moves is a drag, which scrolls like a swipe (finger up = down).
        public bool OnMouse(Mouse m)
        {
            switch (m.Ev_)
            {
                case Mouse.Ev.WheelUp:
                case Mouse.Ev.WheelDown:
                    {
                        bool up = m.Ev_ == Mouse.Ev.WheelUp;
                        if (ShowFleet) return Nav(up ? Tui.Nav.Up : Tui.Nav.Down, false);
                        var over = Hits.At(m.X, m.Y);
                        bool onProcs = over != null && over.Value == Tui.Act.Procs;
                        bool moved = false;
                        for (int i = 0; i < WheelLines; i++)
                            if (Nav(up ? Tui.Nav.Up : Tui.Nav.Down, !onProcs)) moved = true;
                        return moved;
                    }
                case Mouse.Ev.Press:
                    if (m.Button != 0) return false;
                    Press = new PressState { X = m.X, Y = m.Y, LastY = m.Y, Moved = false, Acc = 0, Target = Hits.At(m.X, m.Y) };
                    return false;
                case Mouse.Ev.Drag:
                    {
                        if (Press is not PressState p) return false;
                        if (m.Button != 0 || m.Y == p.LastY) return false;
                        long d = (long)p.LastY - m.Y;
                        p.LastY = m.Y;
                        p.Moved = true;
                        return DragBy(d, p);
                    }
                case Mouse.Ev.Release:
                    {
                        if (Press is not PressState p) return false;
                        Press = null;
                        if (p.Moved) return false;
                        // a click: pressed and released on the same target
                        if (p.Target is not Act t) return false;
                        if (Hits.At(m.X, m.Y) is not Act r) return false;
                        if (t != r) return false;
                        return Act(t);
                    }
                default: return false;
            }
        }

        /// Drag scrolling: the fleet by whole card rows, the page or the
        /// process list (when the drag started on it) by lines.
        bool DragBy(long d, PressState p)
        {
            if (ShowFleet)
            {
                if (Fleet is not FleetM f) return false;
                p.Acc += d;
                long rh = Math.Max(f.Grid_.RowH(0), 1);
                bool mv = false;
                for (; p.Acc >= rh; p.Acc -= rh) mv = Nav(Tui.Nav.Down, false) || mv;
                for (; p.Acc <= -rh; p.Acc += rh) mv = Nav(Tui.Nav.Up, false) || mv;
                return mv;
            }
            bool onProcs = p.Target != null && p.Target.Value == Tui.Act.Procs;
            bool moved = false;
            long cnt = Math.Abs(d);
            for (long i = 0; i < cnt; i++) moved = Nav(d > 0 ? Tui.Nav.Down : Tui.Nav.Up, !onProcs) || moved;
            return moved;
        }

        /// A click on a target: the key it stands for, the host, or scrolling.
        public bool Act(Act a)
        {
            switch (a.Kind)
            {
                case Tui.Act.Tag.Key: return OnKeys(new[] { a.KeyV });
                case Tui.Act.Tag.Host:
                    {
                        int idx = a.HostV;
                        if (idx >= Hosts.Count) return false;
                        // as its number key does in the fleet view
                        if (ShowFleet) ToggleFleet();
                        if (idx != HostI)
                        {
                            HostI = idx;
                            ConnectHost();
                        }
                        return true;
                    }
                case Tui.Act.Tag.Nav: return Nav(a.NavV, true);
                default: return false;
            }
        }

        /// Show or leave the fleet view; its connections are open only while
        /// it is shown.
        public void ToggleFleet()
        {
            if (ShowFleet)
            {
                ShowFleet = false;
                Fleet?.Close();
                Layout.Valid = false;
                return;
            }
            if (Fleet == null)
            {
                try { Fleet = new FleetM(Hosts); } catch (ZErr) { return; }
            }
            Fleet.Open();
            ShowFleet = true;
        }

        /// The host offers process or sensor lists and the btop layout at this
        /// size can show them.
        public bool PanelsAvail()
        {
            if (!PBox.SupportsProcs(Info) && !PBox.SupportsSensors(Info)) return false;
            return Btop.KindOf(Scr.W, Scr.H) != Btop.Kind.Ticker;
        }

        void NextHost()
        {
            if (Hosts.Count < 2) return;
            HostI = (HostI + 1) % Hosts.Count;
            ConnectHost();
        }
        void PrevHost()
        {
            if (Hosts.Count < 2) return;
            HostI = (HostI + Hosts.Count - 1) % Hosts.Count;
            ConnectHost();
        }

        void Zoom(int dir)
        {
            int m = (int)Mode;
            int nm = Math.Clamp(m + dir, 0, ModeSpan.Length - 1);
            Mode = (Mode)nm;
            if (Mode == Mode.Live) Offset = 0;
            ZDirty = true;
        }

        public void Scroll(int dir)
        {
            if (Mode == Mode.Live)
            {
                if (dir > 0)
                {
                    Mode = Mode.H1;
                    Offset = 0;
                    ZDirty = true;
                }
                return;
            }
            long span = ModeSpan[(int)Mode];
            // no further back than the longest retention (the 15m tier: 10
            // years by default): beyond it there is never data
            long oldest = Math.Max(Math.Max(Cfg.Tiers.M15.Retention, Cfg.Tiers.M1.Retention), Cfg.Tiers.Raw.Retention);
            Offset = Math.Clamp(ZF.SatAdd(Offset, ZF.DivFloor(span, 2) * dir), 0, Math.Max(oldest, 0));
            ZDirty = true;
        }
    }
}
