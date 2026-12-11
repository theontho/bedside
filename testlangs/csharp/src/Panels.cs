// panels.zig: the btop view's process and sensors boxes: request state
// (answers from the daemon's `p` / `n` requests, or the local collector), key
// handling and drawing. Requests are sent only while a box is on screen and
// only to daemons that advertise them (`procs=` / `sensors=1` info keys), so
// older daemons never see an unknown request.
using System;
using System.Buffers.Binary;
using System.Collections.Generic;
using System.Linq;

namespace Vitals;

public static partial class Panels
{
    public const int MaxRows = 500;
    public const int MaxSensors = 1024;

    /// Hotkeys of the sort keys, in procs.Key order.
    public static readonly byte[] SortKeys = { (byte)'c', (byte)'m', (byte)'d', (byte)'n', (byte)'e' };

    const ulong NsPerS = 1_000_000_000;

    public sealed class State
    {
        public Procs.Key Key = Procs.Key.Cpu;
        public int Scroll;
        /// the last answers as received (rows and entries point into them in Zig)
        public string Praw = "";
        public Procs.Header Hdr = new();
        public Procs.Row[] Rows = new Procs.Row[MaxRows];
        public int Nrows;
        public bool HaveProcs;
        public string Sraw = "";
        public Sensors.Entry[] Ents = new Sensors.Entry[MaxSensors];
        /// GroupOrder's per-entry group ranks (Zig: a stack array)
        public byte[] GroupRanks = new byte[MaxSensors];
        public int Nents;
        public bool HaveSensors;
        public ulong PReqNs;
        public ulong SReqNs;
        /// set while drawing: the boxes are on screen (requests are made only then)
        public bool WantProcs;
        public bool WantSensors;
        /// process rows that fit in the box (scroll paging, request size)
        public int Visible = 20;

        /// Another host: nothing of the previous one stays.
        public void Reset()
        {
            Nrows = 0;
            Nents = 0;
            HaveProcs = false;
            HaveSensors = false;
            PReqNs = 0;
            SReqNs = 0;
            Scroll = 0;
            Hdr = new Procs.Header();
        }

        public void OnProcs(string payload)
        {
            Praw = payload;
            Nrows = Procs.Parse(Praw, Hdr, Rows);
            HaveProcs = true;
        }
        public void OnProcs(ReadOnlySpan<byte> payload) => OnProcs(B.FromBytes(payload));

        public void OnSensors(string payload)
        {
            Sraw = payload;
            Nents = Sensors.Parse(Sraw, Ents);
            HaveSensors = true;
        }
        public void OnSensors(ReadOnlySpan<byte> payload) => OnSensors(B.FromBytes(payload));

        int WantRows() => Math.Min(MaxRows, Math.Max(40, Scroll + Visible + 20));

        /// Ask the daemon for what the visible boxes show: processes every
        /// sampling interval, at least 2 s and at least the daemon's scan
        /// interval (`interval=` in the P header), sensors every 5 s. Old
        /// daemons (no info key) are never asked.
        public void MaybeRequest(Proto.Conn cn, Tui.Info info, uint intervalS)
        {
            ulong now = Sys.MonoNs();
            // the first answer after a pause has no rates (window=0): ask again in 1 s
            ulong scanS = Hdr.Interval >= 1 && Hdr.Interval <= 60 ? (ulong)Hdr.Interval : 0;
            ulong every = HaveProcs && Hdr.Window == 0 ? NsPerS : Math.Max(Math.Max((ulong)intervalS, 2), scanS) * NsPerS;
            if (WantProcs && SupportsProcs(info) && (PReqNs == 0 || Z.SatSubU(now, PReqNs) >= every))
            {
                PReqNs = now;
                Span<byte> b = stackalloc byte[8];
                BinaryPrimitives.WriteUInt32LittleEndian(b, 4);
                b[4] = (byte)'p';
                b[5] = (byte)Key;
                BinaryPrimitives.WriteUInt16LittleEndian(b.Slice(6), (ushort)WantRows());
                try { cn.Send(b); } catch (ZErr) { }
            }
            if (WantSensors && SupportsSensors(info) && (SReqNs == 0 || Z.SatSubU(now, SReqNs) >= 5 * NsPerS))
            {
                SReqNs = now;
                Span<byte> b = stackalloc byte[5];
                BinaryPrimitives.WriteUInt32LittleEndian(b, 1);
                b[4] = (byte)'n';
                try { cn.Send(b); } catch (ZErr) { }
            }
        }

        /// Standalone TUI: the same answers from an in-process scanner and collector.
        public void LocalRefresh(Procs.Scanner sc, Procs.PowerMean pw, Collector col, Series.Sample sample, double? cpuW)
        {
            var b = new Codec.Buf();
            if (WantProcs)
            {
                if (Key == Procs.Key.Net) sc.WantNet(Sys.MonoNs());
                // every refresh on small hosts (as before); at the long period
                // on hosts with many processes, re-sorting the last scan in
                // between when the key or the scroll position changed
                ulong now0 = Sys.MonoNs();
                bool scan = sc.PeriodNs <= Procs.PeriodSmallNs || sc.WindowS == 0 || sc.Due(now0, 100 * 1_000_000UL);
                if (scan) sc.Scan(now0, pw.Take(cpuW));
                if (scan || PReqNs == 0)
                {
                    PReqNs = now0;
                    try { sc.Write(b, new Procs.Opts { Key = Key, N = WantRows() }); }
                    catch (ZErr) { return; }
                    OnProcs(b.RO());
                }
            }
            ulong now = Sys.MonoNs();
            if (WantSensors && (SReqNs == 0 || Z.SatSubU(now, SReqNs) >= 5 * NsPerS))
            {
                SReqNs = now;
                b.Clear();
                b.Text("t=0\n\n");
                try { col.SensorList(b, sample); }
                catch (ZErr) { return; }
                OnSensors(b.RO());
            }
        }

        /// A key for the boxes; true when handled. Sort keys the host does not
        /// offer do nothing (they are not shown either).
        public bool OnKey(byte k, Tui.Info info)
        {
            for (int i = 0; i < SortKeys.Length; i++)
            {
                if (k != SortKeys[i]) continue;
                if (!HasKey(info, (Procs.Key)i)) return false;
                Key = (Procs.Key)i;
                Scroll = 0;
                PReqNs = 0;
                return true;
            }
            return false;
        }

        /// Scroll the process list by `n` rows (negative: up).
        public void ScrollBy(long n)
        {
            long max = MaxScroll();
            long cur = Scroll;
            Scroll = (int)Math.Clamp(Z.SatAdd(cur, n), 0, max);
            PReqNs = 0;
        }

        internal int MaxScroll()
        {
            ulong total = Math.Max(Z.SatSubU((ulong)Hdr.Procs, (ulong)Hdr.Unreadable), (ulong)Nrows);
            return (int)Z.SatSubU(Math.Min(total, (ulong)MaxRows), (ulong)Visible);
        }
    }

    public static bool SupportsProcs(Tui.Info info)
    {
        string? v = info.Get("procs");
        return v != null && v.Length > 0;
    }

    public static bool SupportsSensors(Tui.Info info) => info.Get("sensors") != null;

    public static bool HasKey(Tui.Info info, Procs.Key k)
    {
        foreach (var name in B.Split(info.Get("procs") ?? "", ','))
            if (name == Procs.KeyName(k)) return true;
        return false;
    }

    // ---------------------------------------------------------------- drawing

    static string CutTo(string s, int n) => Tui.Ucut(s, n);

    /// std.fmt.bufPrint into a `cap`-byte buffer, `catch ""` (btop.fmt).
    static string Cap(int cap, string s) => s.Length > cap ? "" : s;

    static string Human(int cap, double n, string suffix) => Tui.Human(n, suffix, cap);

    /// A byte rate for a column headed "/s": "1.2M", "0".
    static string Rate(double? v)
    {
        if (v is not double x) return "-";
        if (x < 0.5) return "0";
        return Human(24, x, "");
    }

    /// The command line without what the name already says: arguments after
    /// argv[0] when argv[0] is the program itself, else argv[0]'s base name
    /// and the arguments.
    public static string ArgsTail(string name, string args)
    {
        // a path with spaces ("/Applications/Brave Browser.app/…/Brave Browser")
        if (args.Length > 0 && args[0] == '/' && name.Length > 0)
        {
            int pos = 0;
            while (pos <= args.Length)
            {
                int at = B.IndexOf(args, name, pos);
                if (at < 0) break;
                int end = at + name.Length;
                if (at > 0 && args[at - 1] == '/' && (end == args.Length || args[end] == ' '))
                {
                    string pre = args.Substring(0, at);
                    if (pre.IndexOf(' ') < 0 || B.IndexOf(pre, ".app/") >= 0)
                        return B.TrimLeft(args.Substring(end), " ");
                }
                pos = at + 1;
            }
        }
        int sp = args.IndexOf(' ');
        if (sp < 0) sp = args.Length;
        string argv0 = args.Substring(0, sp);
        int slash = argv0.LastIndexOf('/');
        if (slash < 0) return args;
        string bas = argv0.Substring(slash + 1);
        string rest = B.TrimLeft(args.Substring(sp), " ");
        // macOS truncates p_comm to 16 bytes
        if (bas == name || (name.Length >= 15 && B.StartsWith(bas, name))) return rest;
        return args.Substring(argv0.Length - bas.Length);
    }

    enum Col { Pid, Name, User, Cpu, Mem, Disk, Net, Energy }

    struct Want
    {
        public Col C;
        public int W;
        public bool On;
        public Want(Col c, int w, bool on) { C = c; W = w; On = on; }
    }

    static readonly string Down = B.U("▼");
    static readonly string Loading = B.U("loading…");
    static readonly string Deg = B.U("°C");

    /// Zig @min on floats: a NaN operand yields the other one.
    static double ZMin(double a, double b) => double.IsNaN(a) ? b : double.IsNaN(b) ? a : Math.Min(a, b);

    /// The process box: a header row and one row per process, sorted by the
    /// chosen key; the sort keys the host offers are tags in the top border,
    /// the scroll position in the bottom one.
    public static void ProcBox(Tui.App app, Btop.Rect r)
    {
        var s = app.Scr;
        var pv = app.Pv;
        pv.WantProcs = true;
        // the wheel over the box scrolls the list
        app.ProcsOnScreen = app.Hits.Add(r.X, r.Y, r.W, r.H, Tui.Act.Procs);
        var col = Btop.T().ProcBox;
        var inn = Btop.Box(s, r, col, "", "proc");
        // sort keys, right-aligned in the top border: "c cpu" with the hotkey
        // lit; narrower: "c▼ m d"; narrower still: only the active key. The
        // title ("proc", 8 columns with its corner) is never overwritten.
        {
            int fullW = 0;
            int shortW = 0;
            for (int i = 0; i < SortKeys.Length; i++)
            {
                if (!HasKey(app.Info, (Procs.Key)i)) continue;
                fullW += 2 + 2 + Procs.KeyNames[i].Length + (pv.Key == (Procs.Key)i ? 1 : 0);
                shortW += 2 + 1 + (pv.Key == (Procs.Key)i ? 1 : 0);
            }
            const int titleW = 9;
            int mode = fullW + titleW <= r.W ? 2 : shortW + titleW <= r.W ? 1 : 0;
            int end = Math.Max(0, r.W - 1);
            int ki = SortKeys.Length;
            while (ki > 0)
            {
                ki -= 1;
                var k = (Procs.Key)ki;
                if (!HasKey(app.Info, k)) continue;
                bool active = pv.Key == k;
                if (mode == 0 && !active) continue;
                var segs = new Btop.Seg[2];
                segs[0] = new Btop.Seg { T = ((char)SortKeys[ki]).ToString(), St = Btop.HiSt() };
                string t1 = mode == 2 ? Cap(16, " " + Procs.KeyNames[ki] + (active ? Down : "")) : active ? Down : "";
                segs[1] = new Btop.Seg { T = t1, St = active ? Btop.TitleSt() : Btop.Inactive() };
                if (end < titleW + Btop.TagWidth(segs)) break;
                int w = Btop.TagR(s, r, end, 0, col, segs, false);
                if (w == 0) break;
                // a click on the tag sorts as its key does
                app.Hits.Add(r.X + end - w, r.Y, w, 1, Tui.Act.Key(SortKeys[ki]));
                end -= w;
            }
        }
        if (inn.R.W < 14 || inn.R.H < 2) return;
        if (!pv.HaveProcs)
        {
            string m = app.LoadingMsg() ?? Loading;
            inn.Text(Math.Max(0, inn.R.W - Tui.Ulen(m)) / 2, inn.R.H / 2, CutTo(m, inn.R.W), Btop.Plain);
            return;
        }
        int W = inn.R.W;
        int H = inn.R.H;
        pv.Visible = H - 1;
        if (pv.Scroll > pv.MaxScroll()) pv.Scroll = pv.MaxScroll();
        var hdr = pv.Hdr;
        // command lines come only over the Unix socket (proc_args = "local")
        bool anyArgs = false;
        for (int i = 0; i < pv.Nrows; i++) if (pv.Rows[i].Args.Length > 0) anyArgs = true;
        bool netData = false;
        for (int i = 0; i < pv.Nrows; i++) if (pv.Rows[i].Rx != null || pv.Rows[i].Tx != null) netData = true;
        // columns (right to left priority: what is dropped first when narrow)
        var want = new Want[]
        {
            new(Col.Pid, 8, true), // Linux pids reach 7 digits
            new(Col.User, 9, Tui.Privacy == 0 && W >= 66),
            new(Col.Cpu, 6, true),
            new(Col.Mem, 7, true),
            new(Col.Disk, 8, hdr.Keys[(int)Procs.Key.Disk]),
            new(Col.Net, 8, hdr.Keys[(int)Procs.Key.Net] && (netData || pv.Key == Procs.Key.Net)),
            new(Col.Energy, 7, hdr.Keys[(int)Procs.Key.Energy]),
        };
        var on = new bool[want.Length];
        for (int i = 0; i < want.Length; i++) on[i] = want[i].On;
        const int nameMin = 14;
        var dropOrder = new[] { Col.User, Col.Net, Col.Disk, Col.Energy, Col.Pid, Col.Mem };
        while (true)
        {
            int used = 0;
            for (int i = 0; i < want.Length; i++) if (on[i]) used += want[i].W;
            if (used + nameMin <= W) break;
            bool dropped = false;
            foreach (var dc in dropOrder)
            {
                for (int i = 0; i < want.Length; i++)
                {
                    if (want[i].C == dc && on[i] && !IsSortCol(dc, pv.Key))
                    {
                        on[i] = false;
                        dropped = true;
                        break;
                    }
                }
                if (dropped) break;
            }
            if (!dropped) break;
        }
        int fixedW = 0;
        for (int i = 0; i < want.Length; i++) if (on[i]) fixedW += want[i].W;
        int nameW = Math.Max(0, W - fixedW);
        // header row, laid out as the rows are: without the pid column the
        // name comes first
        {
            int x = 0;
            var hs = Btop.TitleSt();
            string prog = Tui.Privacy == 0 && anyArgs && nameW >= 18 ? "Program  Command" : "Program";
            if (!on[0])
            {
                inn.Text(0, 0, prog, hs);
                x = nameW;
            }
            for (int i = 0; i < want.Length; i++)
            {
                if (!on[i]) continue;
                var c = want[i];
                if (c.C == Col.Pid)
                {
                    inn.TextR(x + c.W - 1, 0, "Pid", hs);
                    x += c.W;
                    inn.Text(x, 0, prog, hs);
                    x += nameW;
                    continue;
                }
                string label = c.C switch
                {
                    Col.User => "User",
                    Col.Cpu => "Cpu%",
                    Col.Mem => "Mem",
                    Col.Disk => "Disk/s",
                    Col.Net => "Net/s",
                    Col.Energy => hdr.EnergyEst ? "W est" : "Watts",
                    _ => "",
                };
                bool sortMark = IsSortCol(c.C, pv.Key);
                if (c.C == Col.User) inn.Text(x, 0, label, hs);
                else inn.TextR(x + c.W, 0, label, sortMark ? Btop.HiSt() : hs);
                x += c.W;
            }
        }
        // rows
        int y = 1;
        int ri = pv.Scroll;
        for (; y < H && ri < pv.Nrows; y++, ri++)
        {
            var row = pv.Rows[ri];
            int x = 0;
            if (!on[0])
            {
                ProcName(inn, 0, y, nameW, row, ri);
                x = nameW;
            }
            for (int i = 0; i < want.Length; i++)
            {
                if (!on[i]) continue;
                var c = want[i];
                switch (c.C)
                {
                    case Col.Pid:
                        inn.TextR(x + c.W - 1, y, Z.D(row.Pid), Btop.Gtext());
                        x += c.W;
                        ProcName(inn, x, y, nameW, row, ri);
                        x += nameW;
                        continue;
                    case Col.User:
                        inn.Text(x, y, CutTo(row.User, c.W - 1), Btop.Inactive());
                        break;
                    case Col.Cpu:
                        inn.TextR(x + c.W, y, row.Cpu is double cv ? Cap(24, cv >= 100 ? Z.D(cv, 0) : Z.D(cv, 1)) : "-",
                            Btop.PctStyle(row.Cpu is double cv2 ? ZMin(cv2, 100) : null));
                        break;
                    case Col.Mem:
                        inn.TextR(x + c.W, y, row.Mem is double mv ? Human(24, mv, "") : "-", Btop.Plain);
                        break;
                    case Col.Disk:
                        inn.TextR(x + c.W, y, row.Rd == null && row.Wr == null ? "-" : Rate((row.Rd ?? 0) + (row.Wr ?? 0)), Btop.Plain);
                        break;
                    case Col.Net:
                        inn.TextR(x + c.W, y, row.Rx == null && row.Tx == null ? "-" : Rate((row.Rx ?? 0) + (row.Tx ?? 0)), Btop.Plain);
                        break;
                    case Col.Energy:
                        inn.TextR(x + c.W, y, row.Watts is double wv ? Cap(24, wv >= 10 ? Z.D(wv, 1) : Z.D(wv, 2)) : "-", Btop.Plain);
                        break;
                }
                x += c.W;
            }
        }
        if (pv.Nrows == 0) inn.Text(0, 1, "no readable processes", Btop.Inactive());
        // bottom border: position and what was not readable
        if (!Btop.Bare && r.H >= 3)
        {
            ulong total = Math.Max(Z.SatSubU((ulong)hdr.Procs, (ulong)hdr.Unreadable), (ulong)pv.Nrows);
            int first = Math.Min(pv.Scroll + 1, pv.Nrows);
            int last = Math.Min(pv.Scroll + H - 1, pv.Nrows);
            bool scrollable = total > (ulong)(H - 1);
            string pos = scrollable ? Cap(48, B.U("↑↓ ") + Z.D(first) + "-" + Z.D(last) + "/" + Z.D(total)) : Cap(48, Z.D(total) + " processes");
            int w1 = Btop.Tag(s, r, 2, r.H - 1, col, new[] { new Btop.Seg { T = pos, St = Btop.Gtext() } }, true);
            if ((ulong)hdr.Unreadable > 0)
            {
                string t = Cap(48, Z.D((ulong)hdr.Unreadable) + " other users' not readable");
                if (2 + w1 + Tui.Ulen(t) + 6 <= r.W)
                    Btop.TagR(s, r, Math.Max(0, r.W - 1), r.H - 1, col, new[] { new Btop.Seg { T = t, St = Btop.Inactive() } }, true);
            }
        }
    }

    static bool IsSortCol(Col c, Procs.Key k) => k switch
    {
        Procs.Key.Cpu => c == Col.Cpu,
        Procs.Key.Mem => c == Col.Mem,
        Procs.Key.Disk => c == Col.Disk,
        Procs.Key.Net => c == Col.Net,
        Procs.Key.Energy => c == Col.Energy,
        _ => false,
    };

    /// Program name, then (privacy off, room left) its command line dimmed.
    /// Privacy 1 hides command lines and users, 2 also program names.
    static void ProcName(Btop.Reg inn, int x, int y, int w, Procs.Row row, int i)
    {
        if (w < 2) return;
        string name = Tui.Privacy >= 2 ? Cap(32, "process " + Z.D(i + 1)) : row.Name.Length > 0 ? row.Name : "?";
        int nw = Math.Min(Tui.Ulen(name), w - 1);
        inn.Text(x, y, CutTo(name, nw), Btop.Plain);
        if (Tui.Privacy > 0 || row.Args.Length == 0) return;
        int room = Math.Max(0, w - (nw + 2));
        if (room < 6) return;
        string tail = ArgsTail(row.Name, row.Args);
        if (tail.Length > 0) inn.Text(x + nw + 1, y, CutTo(tail, room), Btop.Inactive());
    }

    // ---------------------------------------------------------------- sensors

    /// Float to u64 the way @intFromFloat(@max(v, 0)) would, saturating
    /// where Zig panics (a hostile "min" reading of 1e30).
    static ulong SatU64(double v)
    {
        if (double.IsNaN(v) || v <= 0) return 0;
        if (v >= 18446744073709551615.0) return ulong.MaxValue;
        return (ulong)v;
    }

    static string UnitText(Sensors.Entry e)
    {
        if (e.Value is not double v) return e.Text.Length > 0 ? e.Text : "-";
        string u = e.Unit;
        const int cap = 24;
        if (u == "C") return Cap(cap, Z.D(v, 0) + Deg);
        if (u == "rpm") return Cap(cap, Z.D(v, 0) + "rpm");
        if (u == "V") return Cap(cap, Z.D(v, 2) + "V");
        if (u == "A") return Cap(cap, Z.D(v, 2) + "A");
        if (u == "W") return Math.Abs(v) < 10 ? Cap(cap, Z.D(v, 2) + "W") : Cap(cap, Z.D(v, 1) + "W");
        if (u == "%") return Cap(cap, Z.D(v, 0) + "%");
        if (u == "min") return Cap(cap, Z.D(SatU64(v) / 60) + "h" + B.PadL(Z.D(SatU64(v) % 60), 2, '0') + "m");
        if (u == "mAh") return Cap(cap, Z.D(v, 0) + "mAh");
        if (u == "Wh") return Cap(cap, Z.D(v, 1) + "Wh");
        return Cap(cap, Z.D(v, 0));
    }

    static Term.Style ValueStyle(Sensors.Entry e)
    {
        if (e.Value is not double v) return Btop.Inactive();
        if (e.Unit == "C") return Btop.TempStyle(v);
        if (e.Max is double m && m > 0) return Btop.PctStyle(100 * v / m);
        return Btop.Plain;
    }

    sealed class GroupSpan
    {
        public string Name = "";
        public int First;
        public int N;
        public int Shown;
        public double? Max;
        public bool Temps;
    }

    /// Indices of the entries by group (known groups in their order, others
    /// by name), then by index. Each entry's group rank is computed once, not
    /// per comparison.
    static void GroupOrder(State pv, uint[] idx, int n)
    {
        var rank = pv.GroupRanks;
        for (int i = 0; i < n; i++) rank[idx[i]] = (byte)Sensors.GroupRank(pv.Ents[(int)idx[i]].Group);
        Array.Sort(idx, 0, n, Comparer<uint>.Create((a, b) =>
        {
            int ga = rank[a];
            int gb = rank[b];
            if (ga != gb) return ga.CompareTo(gb);
            if (ga == Sensors.Groups.Length)
            {
                int o = B.Cmp(pv.Ents[a].Group, pv.Ents[b].Group);
                if (o != 0) return o;
            }
            return a.CompareTo(b);
        }));
    }

    /// The sensors box: groups (cpu, gpu, soc, memory, drives, battery, fans,
    /// board, power, other, voltage, current) flowing down columns. When not
    /// every reading fits, each group shows its hottest (largest) readings and
    /// how many more it has.
    public static void SensorsBox(Tui.App app, Btop.Rect r)
    {
        var s = app.Scr;
        var pv = app.Pv;
        pv.WantSensors = true;
        var col = Btop.T().CpuBox;
        var inn = Btop.Box(s, r, col, "", "sensors");
        if (inn.R.W < 12 || inn.R.H < 1) return;
        if (!pv.HaveSensors)
        {
            string m = app.LoadingMsg() ?? Loading;
            inn.Text(Math.Max(0, inn.R.W - Tui.Ulen(m)) / 2, inn.R.H / 2, CutTo(m, inn.R.W), Btop.Plain);
            return;
        }
        if (pv.Nents == 0)
        {
            inn.Text(0, 0, "no sensors readable on this host", Btop.Inactive());
            return;
        }
        int n = pv.Nents;
        var idx = new uint[n];
        for (int i = 0; i < n; i++) idx[i] = (uint)i;
        GroupOrder(pv, idx, n);
        var spans = new GroupSpan[32];
        int ns = 0;
        for (int i = 0; i < n; i++)
        {
            uint e = idx[i];
            string g = pv.Ents[e].Group;
            if (ns == 0 || spans[ns - 1].Name != g)
            {
                if (ns == spans.Length) break;
                spans[ns] = new GroupSpan { Name = g, First = i, N = 0 };
                ns++;
            }
            var sp = spans[ns - 1];
            sp.N += 1;
            if (pv.Ents[e].Value is double v && pv.Ents[e].Unit == "C")
            {
                sp.Temps = true;
                sp.Max = sp.Max is double mm ? ZMax(mm, v) : v;
            }
        }
        const int cwMin = 24;
        int ncols = Math.Max(1, Math.Min(inn.R.W / cwMin, 6));
        int cw = inn.R.W / ncols;
        int budget = ncols * inn.R.H;
        // too little room for a header and a reading per group: one summary
        // line per group (its hottest or largest reading)
        if (budget < 2 * ns)
        {
            for (int gi = 0; gi < ns; gi++)
            {
                var sp = spans[gi];
                int cx0 = gi / inn.R.H;
                if (cx0 >= ncols) break;
                var g = inn.Sub(cx0 * cw, 0, cw - 1, inn.R.H);
                int y = gi % inn.R.H;
                uint? best = null;
                for (int k = sp.First; k < sp.First + sp.N; k++)
                {
                    uint e = idx[k];
                    if (pv.Ents[e].Value is not double v) continue;
                    if (sp.Temps && pv.Ents[e].Unit != "C") continue;
                    if (best == null || v > pv.Ents[best.Value].Value!.Value) best = e;
                }
                g.Text(0, y, sp.Name, Btop.TitleSt());
                string cnt = " " + Z.D(sp.N);
                if (Tui.Ulen(sp.Name) + Tui.Ulen(cnt) + 10 <= g.R.W) g.Text(Tui.Ulen(sp.Name), y, cnt, Btop.Inactive());
                if (best is uint be) g.TextR(g.R.W, y, UnitText(pv.Ents[be]), ValueStyle(pv.Ents[be]));
            }
            return;
        }
        // one header line per group, then entries round-robin across groups
        int left = Math.Max(0, budget - ns);
        bool progress = true;
        while (left > 0 && progress)
        {
            progress = false;
            for (int gi = 0; gi < ns; gi++)
            {
                var sp = spans[gi];
                if (left == 0) break;
                if (sp.Shown < sp.N)
                {
                    sp.Shown += 1;
                    left -= 1;
                    progress = true;
                }
            }
        }
        // a group whose header alone would end a column moves to the next one
        int cx = 0;
        int cy = 0;
        for (int gi = 0; gi < ns; gi++)
        {
            var sp = spans[gi];
            if (cx >= ncols) break;
            if (cy + 1 >= inn.R.H && sp.Shown > 0 && cy > 0)
            {
                cx += 1;
                cy = 0;
                if (cx >= ncols) break;
            }
            var g = inn.Sub(cx * cw, 0, cw - 1, inn.R.H);
            // header: name, and "+N" / max temperature when entries are hidden
            g.Text(0, cy, sp.Name, Btop.TitleSt());
            if (sp.Shown < sp.N)
            {
                string more = sp.Temps && sp.Max != null
                    ? Cap(32, "+" + Z.D(sp.N - sp.Shown) + " max " + Z.D(sp.Max.Value, 0) + Deg)
                    : Cap(32, "+" + Z.D(sp.N - sp.Shown));
                if (Tui.Ulen(sp.Name) + 1 + Tui.Ulen(more) <= g.R.W) g.TextR(g.R.W, cy, more, Btop.Inactive());
            }
            cy += 1;
            // the shown entries: all in order, or the largest values first
            var pick = new uint[sp.N];
            Array.Copy(idx, sp.First, pick, 0, sp.N);
            if (sp.Shown < sp.N)
                pick = pick.OrderByDescending(e => pv.Ents[e].Value ?? -1e9).ToArray(); // stable, as std.mem.sort
            int shown = 0;
            for (int k = 0; k < sp.N; k++)
            {
                uint e = pick[k];
                if (shown == sp.Shown) break;
                if (cy >= inn.R.H)
                {
                    cx += 1;
                    cy = 0;
                    if (cx >= ncols) break;
                }
                var gg = inn.Sub(cx * cw, 0, cw - 1, inn.R.H);
                var ent = pv.Ents[e];
                string val = UnitText(ent);
                string label = Tui.Privacy >= 2 ? Sys.FmtCut(32, sp.Name + " " + Z.D(k + 1)) : ent.Label;
                int room = Math.Max(0, gg.R.W - (Tui.Ulen(val) + 1));
                gg.Text(0, cy, CutTo(label, room), Btop.Plain);
                gg.TextR(gg.R.W, cy, val, ValueStyle(ent));
                cy += 1;
                shown += 1;
            }
        }
    }

    /// Zig @max on floats: a NaN operand yields the other one.
    static double ZMax(double a, double b) => double.IsNaN(a) ? b : double.IsNaN(b) ? a : Math.Max(a, b);
}
