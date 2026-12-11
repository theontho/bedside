// tui.zig, App drawing: the frame dispatch (fleet, jobs, btop, classic) and
// the classic view's header, footer and panels.
using System;
using St = Vitals.Term.Style;
using ZF = Vitals.Z;
using FleetM = Vitals.Fleet;

namespace Vitals;

public static partial class Tui
{
    public sealed partial class App
    {
        static readonly string sTooSmall = "vitals: too small";
        static readonly string sJBack = "j back";

        public void Draw()
        {
            var s = Scr;
            s.Clear();
            Hits.Clear();
            // only the btop host view has a page taller than the window
            Vmax = 0;
            Vpage = 0;
            ProcsOnScreen = false;
            // the boxes drawn below ask again: none shown (classic, jobs, fleet,
            // `o`, too small) means no process or sensor requests
            Pv.WantProcs = false;
            Pv.WantSensors = false;
            bool tiny = Style == Style_.Btop && !ShowJobs ? (s.W < 16 || s.H < 2) : (s.W < 20 || s.H < 5);
            if (tiny)
            {
                s.Text(0, 0, sTooSmall, St.Dim_, s.W);
                return;
            }
            if (ShowFleet && Fleet is FleetM f)
            {
                FleetM.Draw(f, s, Status, Hits);
                return;
            }
            if (ShowJobs)
            {
                Jobs.Price = Info.Num("price_per_kwh");
                Jobs.Currency = Info.Get("currency") ?? "$";
                Jobs.Macos = (Info.Get("os") ?? "") == "macos";
                string? lm = LoadingMsg();
                if (lm != null && Connecting)
                {
                    s.Text(0, 0, HostName(), St.Bold_, s.W);
                    s.Text(0, 2, lm, St.Dim_, s.W);
                    return;
                }
                // the daemon advertises job tracking with jobs=1 (Linux and macOS);
                // only judge once the host's info has arrived
                // (jobs=0: off in its config)
                string? jv = Info.Get("jobs");
                Jobs.Off = jv != null && jv == "0";
                bool? tracked = Info.Get("host") == null ? null : jv != null && jv == "1";
                Jobs.Draw(s, HostName(), Conn != null, tracked);
                // its footer, when drawn, starts with "j back"
                if (s.W >= 6)
                {
                    int row = (s.H - 1) * s.W;
                    bool ok = true;
                    for (int i = 0; i < 6; i++) ok = ok && s.Back[row + i].Ch == sJBack[i];
                    if (ok) Hits.Add(0, s.H - 1, 6, 1, Tui.Act.Key('j'));
                }
                return;
            }
            if (Style == Style_.Btop && Btop.Fits(s.W, s.H))
            {
                Btop.Draw(this);
                return;
            }
            {
                if (LoadingMsg() is string lm)
                {
                    // classic has no frames to keep: host line, message, footer
                    s.Text(0, 0, HostName(), St.Bold_, s.W);
                    s.Text(Math.Max(s.W - Ulen(lm), 0) / 2, s.H / 2, lm, St.Dim_, s.W);
                    Footer(s.H - 1, s.W);
                    return;
                }
            }
            int cols = s.W;
            int rows = s.H;
            int ncol = cols < 84 ? 1 : 2;
            int colw = ncol == 1 ? Math.Min(cols, 72) : (cols - 3) / 2;
            Narrow = ncol == 1;
            var heights = new int[16];
            var p0 = new P { Scr = s, X = 0, W = colw, Y = 0, Dry = true };
            int measure(int gh, int[] output) => Panels(p0, gh, output);
            var gd = new GpuDesc[MaxGpus];
            var key = new LayoutKey(cols, rows, HostI, measure(0, heights), Gpus(gd), 0);
            int np = Layout.Plan(key, rows, ncol, measure, heights);
            int ghh = Layout.Gh;
            // header
            var d = Derive(Dir);
            Header(d, ncol == 1 ? colw : cols);
            if (ncol == 1)
            {
                int y = 1;
                for (int pi = 0; pi < np; pi++)
                {
                    Panel(pi, new P { Scr = s, X = 0, W = colw, Y = y, Dry = false }, ghh);
                    y += heights[pi];
                }
                Footer(y, colw);
            }
            else
            {
                int yl = 1, yr = 1;
                for (int pi = 0; pi < np; pi++)
                {
                    if (Layout.Side[pi] == 0)
                    {
                        Panel(pi, new P { Scr = s, X = 0, W = colw, Y = yl, Dry = false }, ghh);
                        yl += heights[pi];
                    }
                    else
                    {
                        Panel(pi, new P { Scr = s, X = colw + 3, W = colw, Y = yr, Dry = false }, ghh);
                        yr += heights[pi];
                    }
                }
                int bottom = Math.Max(yl, yr);
                for (int y = 1; y < Math.Min(bottom, rows); y++) s.Put(colw + 1, y, 0x2502, St.Dim_);
                Footer(bottom, cols);
            }
        }

        public static int Sum(int[] h, int n)
        {
            int t = 0;
            for (int i = 0; i < n; i++) t += h[i];
            return t;
        }

        public static int TwoColHeight(int[] h, int n)
        {
            int hl = 0, hr = 0;
            for (int i = 0; i < n; i++)
            {
                if (hl <= hr) hl += h[i];
                else hr += h[i];
            }
            return Math.Max(hl, hr);
        }

        /// " · cached 12s ago" while the shown values come from the host cache.
        public string CachedLabel()
        {
            if (CachedAt == 0) return "";
            return Cap(48, B.U(" · cached ") + ZF.D(Math.Max(0, Sys.Now() - CachedAt)) + "s ago", "");
        }

        public string HostName() => Masked(1, "host ", HostI + 1, Info.Get("host") ?? Hosts[HostI].Name, 24);

        /// The CPU model, or "CPU" at privacy 2.
        public string CpuModel() => Privacy >= 2 ? "CPU" : Info.Get("cpu") ?? "CPU";

        void Header(Derived d, int w)
        {
            var s = Scr;
            string host = HostName();
            var tm = Sys.LocalTm(LastT > 0 ? LastT : Sys.Now());
            string clock = ZF.D0(tm.hour, 2) + ":" + ZF.D0(tm.min, 2) + ":" + ZF.D0(tm.sec, 2);
            string pw = d.Watts is double x0 ? Cap(32, B.U("↯") + WattsStr(x0), "") : "";
            int used = Ulen(host) + clock.Length + Ulen(pw);
            int gap = w > used ? w - used : 1;
            int x = s.Text(0, 0, host, St.Bold_, w);
            string cl = CachedLabel();
            if (cl.Length > 0 && x + Ulen(cl) + 2 < gap / 2 + x) x += s.Text(x, 0, cl, St.Dim_, w - x);
            x += gap / 2;
            x += s.Text(x, 0, pw, St.Fgc(Term.Color.Yellow), w - Math.Min(x, w));
            x += gap - gap / 2;
            s.Text(x, 0, clock, St.Dim_, w - Math.Min(x, w));
        }

        static readonly string sUp = B.U("▲ "), sDown = B.U("▼ "), sLeft = B.U("←"), sRight = B.U("→");

        public void Footer(int y, int w)
        {
            var s = Scr;
            if (y >= s.H) return;
            // a page taller than the window: rows above and below, kept in view
            string up = Vscroll > 0 ? Cap(24, sUp + ZF.D(Vscroll) + " rows", "") : "";
            string down = Vscroll < Vmax ? Cap(24, sDown + ZF.D(Vmax - Vscroll) + " rows", "") : "";
            if (StatusLen > 0)
            {
                var ss = new Hint[]
                {
                    new(Status, st: St.Fgc(Term.Color.Yellow)),
                    new(up, Tui.Act.Nav(Tui.Nav.PageUp)),
                    new(down, Tui.Act.Nav(Tui.Nav.PageDown)),
                };
                HintLine(s, y, w, ss, 1, Hits);
                return;
            }
            string m = ModeName[(int)Mode];
            string mode = Offset > 0 ? Cap(32, m + " -" + ZF.D(ZF.DivFloor(Offset, 3600)) + "h", m) : m;
            bool btop_ = Style == Style_.Btop;
            var segs = new Hint[]
            {
                new("q quits"),
                new(mode),
                new("+", Tui.Act.Key('+')),
                new("/", join: true),
                new("-", Tui.Act.Key('-'), join: true),
                new(" zoom", join: true),
                new(sLeft, Tui.Act.Key('h')),
                new(sRight, Tui.Act.Key('l'), join: true),
                new(" scroll", join: true),
                new(btop_ ? "b classic" : "b btop", Tui.Act.Key('b')),
                new(!btop_ ? "" : NetSync ? "s unsync" : "s sync", Tui.Act.Key('s')),
                new(!(btop_ && PanelsAvail()) ? "" : Pv.WantProcs || Pv.WantSensors ? "o hide procs" : "o procs", Tui.Act.Key('o')),
                new(Hosts.Count > 1 ? "tab host" : "", Tui.Act.Key('\t')),
                new("j jobs", Tui.Act.Key('j')),
                new(Privacy switch { 0 => "p privacy", 1 => "p privacy:names", _ => "p privacy:all" }, Tui.Act.Key('p')),
                new(ZF.D(IntervalS) + "s"),
                new(up, Tui.Act.Nav(Tui.Nav.PageUp)),
                new(down, Tui.Act.Nav(Tui.Nav.PageDown)),
            };
            HintLine(s, y, w, segs, segs.Length - 2, Hits);
        }

        /// A panel's drawing position (Zig copies it by value: a struct, passed by ref).
        struct P
        {
            public Term.Screen Scr;
            public int X, W, Y;
            public bool Dry;
            public int Lines;

            public readonly int Row() => Y + Lines;
            public void Nl() => Lines += 1;
            public readonly int Txt(int col, string s, St st)
            {
                if (Dry || col >= W) return Ulen(s);
                return Scr.Text(X + col, Row(), s, st, W - col);
            }
            public readonly void Rep(int col, int ch, int n, St st)
            {
                if (Dry) return;
                for (int i = 0; i < n && col + i < W; i++) Scr.Put(X + col + i, Row(), ch, st);
            }
            public readonly void Put(int col, int ch, St st)
            {
                if (Dry || col >= W) return;
                Scr.Put(X + col, Row(), ch, st);
            }
        }

        static readonly string sSecPre = B.U("─ ");

        static void Section(ref P p, string title)
        {
            int x = p.Txt(0, sSecPre, St.Dim_);
            x += p.Txt(x, title, St.Bold_);
            x += p.Txt(x, " ", St.Plain);
            if (x < p.W) p.Rep(x, 0x2500, p.W - x, St.Dim_);
            p.Nl();
        }

        static void Bar(ref P p, int col, double? pct, int bw)
        {
            if (pct is not double v)
            {
                p.Rep(col, 0x00B7, bw, St.Dim_);
                return;
            }
            int n = (int)ZF.Round(FClamp(v, 0, 100) / 100 * (double)bw);
            p.Rep(col, 0x2588, n, PctColor(v));
            p.Rep(col + n, 0x2591, bw - n, St.Dim_);
        }

        static readonly string sSquare = B.U("■");

        /// RAM split as Activity Monitor shows it: app, wired, compressed,
        /// cached files and free, as one stacked bar plus a legend line. macOS
        /// reports the split directly; on Linux wired is unreclaimable kernel
        /// memory, compressed is zram and app the rest of used.
        static void RamStacked(ref P p, Dir d, double mt, string right, int rw, bool linux)
        {
            double app_ = d.Get("mem.app") ?? 0;
            double wired = d.Get("mem.wired") ?? 0;
            double? compV = d.Get("mem.comp") ?? d.Get("zram.mem");
            double comp = compV ?? 0;
            double free = d.Get("mem.free") ?? 0;
            double rest = FMax(0, mt - app_ - wired - comp - free);
            double cache = FMin(d.Get("mem.cache") ?? rest, rest);
            var all = new (string Name, double V, St St)[]
            {
                (linux ? "used" : "app", app_, St.Fgc(Term.Color.Yellow)),
                (linux ? "kernel" : "wired", wired, St.Fgc(Term.Color.Red)),
                (linux ? "zram" : "comp", comp, St.Fgc(Term.Color.Magenta)),
                ("cache", cache, St.Fgc(Term.Color.Cyan)),
            };
            var segs = new System.Collections.Generic.List<(string Name, double V, St St)>(4);
            for (int i = 0; i < all.Length; i++)
            {
                if (i == 2 && compV == null) continue;
                segs.Add(all[i]);
            }
            double used = app_ + wired + comp;
            double pct = 100 * used / mt;
            string value = Cap(16, B.PadL(ZF.D(pct, 0), 3) + "%", "");
            int vw = Math.Max(4, Ulen(value));
            int need = 4 + 1 + 1 + vw + 1 + rw;
            int bw = p.W > need + 4 ? p.W - need : 4;
            p.Txt(0, "RAM", St.Bold_);
            int x = 5;
            double acc = 0;
            int drawn = 0;
            foreach (var sg in segs)
            {
                acc += sg.V;
                int upto = (int)ZF.Round(FClamp(acc / mt, 0, 1) * (double)bw);
                if (upto > drawn)
                {
                    p.Rep(x + drawn, 0x2588, upto - drawn, sg.St);
                    drawn = upto;
                }
            }
            if (bw > drawn) p.Rep(x + drawn, 0x2591, bw - drawn, St.Dim_);
            x += bw + 1;
            x += vw - Ulen(value);
            x += p.Txt(x, value, PctColor(pct));
            x += 1;
            int rl = Ulen(right);
            if (rw > rl) x += rw - rl;
            p.Txt(x, right, St.Plain);
            p.Nl();
            // legend: ■app ■wired ■comp ■cache free (trailing items dropped when narrow)
            int lx = 4;
            bool broke = false;
            foreach (var sg in segs)
            {
                string t = sg.Name + " " + Human(sg.V * 1048576, "");
                if (t.Length > 32) continue;
                if (lx > 5) lx += 1;
                if (lx + 1 + Ulen(t) > p.W)
                {
                    broke = true;
                    break;
                }
                lx += p.Txt(lx, sSquare, sg.St);
                lx += p.Txt(lx, t, St.Dim_);
                lx += 1;
            }
            if (!broke)
            {
                string t = Cap(32, "free " + Human(free * 1048576, ""), "");
                if (lx > 5) lx += 1;
                if (lx + Ulen(t) <= p.W) p.Txt(lx, t, St.Dim_);
            }
            p.Nl();
        }

        static readonly string sNa = " n/a";

        /// LABEL ████░░░ 42% right   (bar fills the width left over).
        static void BarLine(ref P p, string label, double? pct, string right, int rw, string? valueIn, int lw)
        {
            string value = valueIn ?? (pct is double v ? Cap(16, B.PadL(ZF.D(v, 0), 3) + "%", "") : sNa);
            int vw = Math.Max(4, Ulen(value));
            int need = lw + 1 + 1 + vw + 1 + rw;
            int bw = p.W > need + 4 ? p.W - need : 4;
            p.Txt(0, label, St.Bold_);
            int x = lw + 1;
            Bar(ref p, x, pct, bw);
            x += bw + 1;
            x += vw - Ulen(value);
            x += p.Txt(x, value, PctColor(pct));
            x += 1;
            int rl = Ulen(right);
            if (rw > rl) x += rw - rl;
            p.Txt(x, right, St.Plain);
            p.Nl();
        }

        /// Multi-row block graph of the last w values, h rows tall.
        static void Graph(ref P p, IAt src, int h, double top, St? tint)
        {
            int w = p.W;
            int r = h;
            while (r > 0)
            {
                r -= 1;
                if (!p.Dry)
                {
                    for (int i = 0; i < w; i++)
                    {
                        float? v = src.At(w, i);
                        long lv = 0;
                        if (v is float x)
                        {
                            double frac = top > 0 ? FMax(0, (double)x) / top : 0;
                            lv = (long)ZF.Round(FMin(1.0, frac) * (double)(h * 8));
                            if (x > 0 && lv == 0) lv = 1;
                        }
                        long cell = lv > (long)r * 8 ? Math.Min(8, lv - (long)r * 8) : 0;
                        if (cell > 0)
                        {
                            St st = tint ?? (top == 100 ? PctColor(v is float y ? (double)y : null) : St.Dim_);
                            p.Put(i, Blocks[cell], st);
                        }
                        else if (r == 0)
                        {
                            p.Put(i, 0x2581, St.Dim_);
                        }
                    }
                }
                p.Nl();
            }
        }

        /// The last values of a zoom series (Zig: ZSrc over app.z.*[0..n]).
        public readonly struct ZSrc : IAt
        {
            readonly float[] v;
            readonly int len;
            public ZSrc(float[] v, int len)
            {
                this.v = v;
                this.len = len;
            }
            public float? At(int n, int i)
            {
                if (n > len)
                {
                    if (i < n - len) return null;
                    return At(len, i - (n - len));
                }
                float x = v[len - n + i];
                return float.IsNaN(x) ? null : x;
            }
            public float Max(int n)
            {
                float m = 0;
                int k = Math.Min(n, len);
                for (int i = len - k; i < len; i++) if (!float.IsNaN(v[i])) m = FMax(m, v[i]);
                return m;
            }
        }

        public bool Zoomed() => Mode != Mode.Live && Z.N > 0;

        /// Narrow layouts: per-core percentages only, as compact numbers that
        /// wrap ("51 50 │ 72 53 ..."), with the E|P separator before core `brk`.
        static void CoreNumbers(ref P p, double[] cores, int nc, int? brk)
        {
            int x = 0;
            for (int i = 0; i < nc; i++)
            {
                double v = cores[i];
                uint pct = (uint)ZF.Round(FClamp(v, 0, 100));
                string t = ZF.D(pct);
                bool sep = brk != null && brk.Value == i && i > 0;
                int need = (x > 0 ? 1 : 0) + (sep ? 2 : 0) + t.Length;
                if (x > 0 && x + need > p.W)
                {
                    p.Nl();
                    x = 0;
                }
                if (x > 0) x += 1;
                if (sep)
                {
                    p.Put(x, 0x2502, St.Dim_);
                    x += 2;
                }
                x += p.Txt(x, t, PctColor(v));
            }
            p.Nl();
        }

        static void CoreStrip(ref P p, double[] cores, int n, int h, (int E, int P)? groups)
        {
            if (n == 0) return;
            int w = p.W;
            int gap = 2 * n - 1 <= w ? 1 : 0;
            int room = w - (groups != null ? 1 : 0);
            int cw = Math.Clamp(Math.Max((room + gap) / n - gap, 0), 1, 5);
            int perLine = Math.Max(1, (w + gap) / (cw + gap));
            int? brk = null;
            if (groups is var (ge, _) && gap == 1 && n * (cw + gap) + 1 <= w) brk = ge;
            for (int start = 0; start < n; start += perLine)
            {
                int end = Math.Min(n, start + perLine);
                int clen = end - start;
                int r = h;
                while (r > 0)
                {
                    r -= 1;
                    int x = 0;
                    for (int i = 0; i < clen; i++)
                    {
                        double v = cores[start + i];
                        if (brk is int b && start + i == b)
                        {
                            p.Put(x, 0x2502, St.Dim_);
                            x += 1;
                        }
                        long lv = (long)ZF.Round(FClamp(v, 0, 100) / 100 * (double)(h * 8));
                        if (v >= 1 && lv == 0) lv = 1;
                        long cell = lv > (long)r * 8 ? Math.Min(8, lv - (long)r * 8) : 0;
                        if (cell > 0) p.Rep(x, Blocks[cell], cw, PctColor(v));
                        else if (r == 0) p.Rep(x, 0x2581, cw, St.Dim_);
                        x += cw;
                        if (gap == 1 && i < clen - 1) x += 1;
                    }
                    p.Nl();
                }
                // per-core percentage under each column (needs 2+ cells per core)
                if (cw >= 2)
                {
                    int x = 0;
                    for (int i = 0; i < clen; i++)
                    {
                        double v = cores[start + i];
                        if (brk is int b && start + i == b)
                        {
                            p.Put(x, 0x2502, St.Dim_);
                            x += 1;
                        }
                        uint pct = (uint)ZF.Round(FClamp(v, 0, 100));
                        string txt = cw >= 4 ? ZF.D(pct) + "%" : ZF.D(Math.Min(pct, cw >= 3 ? 100u : 99u));
                        int pad = Math.Max(cw - txt.Length, 0);
                        p.Txt(x + pad, txt, PctColor(v));
                        x += cw;
                        if (gap == 1 && i < clen - 1) x += 1;
                    }
                    p.Nl();
                }
            }
        }

        int Panels(P p0, int gh, int[] heights)
        {
            int n = 0;
            for (int i = 0; i < 2 + MaxGpus + 3; i++)
            {
                int? h = Panel(i, p0, gh);
                if (h == null) continue;
                heights[n] = h.Value;
                n += 1;
            }
            return n;
        }

        /// Draw panel `k` (cpu, gpus, power, network, disk); null if absent.
        /// Panel indices are compacted: the k-th existing panel.
        int? Panel(int k, P p0, int gh)
        {
            var gd = new GpuDesc[MaxGpus];
            int ng = Gpus(gd);
            var p = p0;
            // map compact index -> kind
            if (k == 0) CpuPanel(ref p, gh);
            else if (k <= ng) GpuPanel(ref p, gh, gd[k - 1], k - 1);
            else if (k == ng + 1) PowerPanel(ref p, gh);
            else if (k == ng + 2) NetPanel(ref p, gh);
            else if (k == ng + 3)
            {
                if (!DiskPanel(ref p)) return null;
            }
            else return null;
            return p.Lines;
        }

        static int RightWidth(int w) => Math.Clamp(w / 3, 6, 13);

        static readonly string sDegC = B.U("°C");
        static readonly string sDot2 = B.U("  ·  ");
        static readonly string sGe90 = B.U(" ≥90%");

        void CpuPanel(ref P p, int gh)
        {
            var d = Dir;
            Section(ref p, CpuModel());
            int rw = RightWidth(p.W);
            string temp = d.Get("t.cpu") is double t0 ? Cap(16, ZF.D(t0, 0) + sDegC, "") : "";
            double? cpu = Zoomed() ? LastZ(Z.Cpu, Z.N) : d.Get("cpu");
            BarLine(ref p, "CPU", cpu, temp, rw, null, 4);
            if (gh > 0)
            {
                if (Zoomed()) Graph(ref p, new ZSrc(Z.Cpu, Z.N), gh, 100, null);
                else Graph(ref p, HCpu, gh, 100, null);
            }
            var cores = new double[256];
            int nc = 0;
            while (nc < cores.Length)
            {
                string nm = "c." + ZF.D(nc);
                if (d.Get(nm) is double v) cores[nc] = v;
                else
                {
                    if (!d.Map.ContainsKey(nm)) break;
                    cores[nc] = 0;
                }
                nc++;
            }
            if (nc > 0)
            {
                int ch = gh == 0 ? 1 : gh <= 4 ? 2 : 3;
                (int, int)? groups = null;
                // cores.e comes from the daemon: never more than the cores shown
                if (Info.Num("cores.e") is double e)
                {
                    int ne = (int)Sys.ClampUsize(e, nc);
                    groups = (ne, nc - ne);
                }
                if (Narrow) CoreNumbers(ref p, cores, nc, groups is var (g0, _) ? g0 : null);
                else CoreStrip(ref p, cores, nc, ch, groups);
                int top = 0;
                int hot = 0;
                for (int i = 0; i < nc; i++)
                {
                    if (cores[i] > cores[top]) top = i;
                    if (cores[i] >= 90) hot += 1;
                }
                string detail = "";
                if (d.Get("cpu.e") is double ee && d.Get("cpu.p") is double pp)
                    detail = Cap(48, "E " + ZF.D(ee, 0) + "%  P " + ZF.D(pp, 0) + "%" + sDot2, "");
                string line = hot > 0
                    ? Cap(160, detail + "max c" + ZF.D(top) + " " + ZF.D(cores[top], 0) + "%" + sDot2 + ZF.D(hot) + " of " + ZF.D(nc) + sGe90, "")
                    : Cap(160, detail + "max c" + ZF.D(top) + " " + ZF.D(cores[top], 0) + "%" + sDot2 + ZF.D(nc) + " cores", "");
                p.Txt(0, line, St.Dim_);
                p.Nl();
            }
            // RAM / swap (MiB series)
            if (d.Get("mem.total") is double mt)
            {
                double mu = d.Get("mem.used") ?? 0;
                string right = Cap(40, Human(mu * 1048576, "") + "/" + Human(mt * 1048576, ""), "");
                if (d.Get("mem.app") != null && mt > 0) RamStacked(ref p, d, mt, right, rw, (Info.Get("os") ?? "") == "linux");
                else BarLine(ref p, "RAM", mt > 0 ? 100 * mu / mt : null, right, rw, null, 4);
                if (gh > 0)
                {
                    int rh = Math.Max(1, gh / 2);
                    if (Zoomed()) Graph(ref p, new ZSrc(Z.Ram, Z.N), rh, 100, null);
                    else Graph(ref p, HRam, rh, 100, null);
                }
            }
            if (d.Get("swap.total") is double stt && stt > 0)
            {
                double su = d.Get("swap.used") ?? 0;
                string right = Cap(40, Human(su * 1048576, "") + "/" + Human(stt * 1048576, ""), "");
                BarLine(ref p, "SWAP", 100 * su / stt, right, rw, null, 4);
            }
            if (d.Get("psi.mem") is double pm && pm >= 1)
            {
                p.Txt(0, Cap(96, "memory pressure " + ZF.D(pm, 0) + "% stalled  io " + ZF.D(d.Get("psi.io") ?? 0, 0) + "%", ""), St.Fgc(Term.Color.Yellow));
                p.Nl();
            }
        }

        public static double? LastZ(float[] v, int n)
        {
            int i = n;
            while (i > 0)
            {
                i -= 1;
                if (!float.IsNaN(v[i])) return v[i];
            }
            return null;
        }

        static readonly string[][] memsNvidia = { new[] { "VRAM", "mem", "memt" }, new[] { "", "", "" } };
        static readonly string[][] memsAmd = { new[] { "VRAM", "vram", "vramt" }, new[] { "SHRD", "gtt", "gttt" } };
        static readonly string[][] memsApple = { new[] { "GMEM", "mem", "memt" }, new[] { "", "", "" } };

        void GpuPanel(ref P p, int gh, GpuDesc g, int gi)
        {
            var d = Dir;
            string pre = g.Prefix;
            Section(ref p, Privacy >= 2 ? "GPU" : g.Name);
            int rw = RightWidth(p.W);
            string tkey = g.Kind == GpuKind.Amd ? "t.agpu" : pre + ".t";
            string temp = d.Get(tkey) is double t0 ? Cap(16, ZF.D(t0, 0) + sDegC, "") : "";
            double? util = Zoomed() ? LastZ(Z.Gpu[gi], Z.N) : d.Get(pre + ".u");
            BarLine(ref p, "GPU", util, temp, rw, null, 4);
            if (gh > 0)
            {
                if (Zoomed()) Graph(ref p, new ZSrc(Z.Gpu[gi], Z.N), gh, 100, null);
                else Graph(ref p, HGpu[gi], gh, 100, null);
            }
            var mems = g.Kind switch { GpuKind.Nvidia => memsNvidia, GpuKind.Amd => memsAmd, _ => memsApple };
            foreach (var m in mems)
            {
                if (m[0].Length == 0) continue;
                if (d.Get(pre + "." + m[1]) is not double used) continue;
                if (d.Get(pre + "." + m[2]) is not double total) continue;
                if (total <= 0) continue;
                string right = Cap(40, Human(used * 1048576, "") + "/" + Human(total * 1048576, ""), "");
                BarLine(ref p, m[0], 100 * used / total, right, rw, null, 4);
            }
            if (g.Kind == GpuKind.Nvidia)
            {
                double? sm = d.Get(pre + ".sm");
                double? thr = d.Get(pre + ".thr");
                if (sm is double clk)
                {
                    uint t = thr is double x ? (uint)Sys.ClampUsize(x, uint.MaxValue) : 0;
                    string why = (t & 0x20) != 0 || (t & 0x40) != 0 ? "  thermal throttle" : (t & 0x4) != 0 ? "  power cap" : "";
                    p.Txt(0, Cap(96, ZF.D(clk, 0) + " MHz" + why, ""), why.Length > 0 ? St.Fgc(Term.Color.Yellow) : St.Dim_);
                    p.Nl();
                }
            }
        }

        static readonly string sBolt = B.U("↯ ");
        static readonly string sTotal = B.U(" total · ");
        static readonly string sApprox = B.U("≈");
        static readonly string sPerH = B.U("/h · ");

        void PowerPanel(ref P p, int gh)
        {
            var pw = Power(Dir);
            Section(ref p, "Power");
            int x = p.Txt(0, sBolt, St.Fgc(Term.Color.Yellow));
            if (pw.Total is double t)
            {
                x += p.Txt(x, WattsStr(t), St.Bold_);
                x += p.Txt(x, Cap(96, sTotal + pw.Label, ""), St.Dim_);
            }
            else x += p.Txt(x, "total n/a", St.Dim_);
            // extras (right aligned)
            string extra = "";
            if (Dir.Get("batt") is double bt)
            {
                double ac = Dir.Get("ac") ?? 0;
                extra = Cap(96, "batt " + ZF.D(bt, 0) + "%" + (ac > 0 ? " AC" : ""), "");
            }
            if (extra.Length > 0 && x + 2 + Ulen(extra) <= p.W) p.Txt(p.W - Ulen(extra), extra, St.Dim_);
            p.Nl();
            if (gh > 0)
            {
                if (Zoomed())
                {
                    var z = new ZSrc(Z.Watts, Z.N);
                    Graph(ref p, z, Math.Max(1, gh / 2), FMax((double)z.Max(p.W), 1), St.Fgc(Term.Color.Yellow));
                }
                else if (HWatts.Max(p.W) > 0)
                {
                    double limits = 0;
                    for (int i = 0; i < pw.N; i++) limits += pw.Parts[i].Limit ?? 0;
                    Graph(ref p, HWatts, Math.Max(1, gh / 2), FMax(FMax((double)HWatts.Max(p.W), limits), 1), St.Fgc(Term.Color.Yellow));
                }
            }
            double rf = pw.Total ?? 1;
            int lw = 4;
            for (int i = 0; i < pw.N; i++)
            {
                rf = FMax(rf, pw.Parts[i].W ?? 0);
                lw = Math.Max(lw, pw.Parts[i].Label.Length);
            }
            int rw = RightWidth(p.W);
            for (int i = 0; i < pw.N; i++)
            {
                var pt = pw.Parts[i];
                if (pt.W is not double w)
                {
                    BarLine(ref p, pt.Label, null, "", rw, "n/a", lw);
                    continue;
                }
                string right = pt.Limit is double l ? Cap(32, "of " + ZF.D(l, 0) + "W", "")
                    : pw.Total != null ? Cap(32, ZF.D(100 * w / rf, 0) + "% of total", "") : "";
                BarLine(ref p, pt.Label, 100 * w / (pt.Limit ?? rf), right, rw, WattsStr(w), lw);
            }
            // cost line
            if (Info.Num("price_per_kwh") is double price)
            {
                string cur = Info.Get("currency") ?? "$";
                if (Zoomed())
                {
                    string line = Cap(128, ModeName[(int)Mode] + " window: " + ZF.D(Z.Kwh, 2) + " kWh = " + cur + ZF.D(Z.Kwh * price, 2) + " (" + cur + ZF.D(price, 2) + "/kWh)", "");
                    p.Txt(0, line, St.Dim_);
                    p.Nl();
                }
                else if (pw.Total is double tt)
                {
                    bool wallKnown = pw.Label == "whole Mac";
                    double bas = Info.Num("baseline_watts") ?? 30;
                    double eff = Info.Num("psu_efficiency") ?? 0.9;
                    double? pwall = Dir.Get("p.wall");
                    double wall = pwall is double pl ? pl : wallKnown ? tt : (tt + bas) / eff;
                    string line = Cap(128, cur + ZF.D(wall / 1000 * price, 3) + sPerH + cur + ZF.D(wall * 24 / 1000 * price, 2) + "/day at " +
                        (pwall != null || wallKnown ? "" : sApprox) + ZF.D(wall, 0) + "W" + (pwall != null ? " wall" : wallKnown ? "" : " wall est."), "");
                    p.Txt(0, line, St.Dim_);
                    p.Nl();
                }
            }
            if (pw.Note.Length > 0)
            {
                p.Txt(0, pw.Note, St.Dim_);
                p.Nl();
            }
        }

        static readonly string sDn = B.U("▼"), sUpA = B.U(" ▲");

        /// Disks: read/write rates and busy % per physical disk, then space per
        /// filesystem. Returns false when the host reports neither.
        bool DiskPanel(ref P p)
        {
            var d = Dir;
            bool any = false;
            foreach (var name in d.Names)
            {
                if (name.StartsWith("d.", StringComparison.Ordinal) || name.StartsWith("fs.", StringComparison.Ordinal))
                {
                    any = true;
                    break;
                }
            }
            if (!any) return false;
            Section(ref p, "Disk");
            int rw = RightWidth(p.W);
            // I/O, busiest first is overkill: keep the kernel's order, skip idle
            // disks that have never shown activity in this view.
            int lw = 4;
            foreach (var name in d.Names)
                if (name.StartsWith("d.", StringComparison.Ordinal) && name.EndsWith(".u", StringComparison.Ordinal))
                    lw = Math.Max(lw, Math.Min(Math.Max(Ulen(name) - 4, 0), 10));
            int diskI = 0;
            foreach (var name in d.Names)
            {
                if (!name.StartsWith("d.", StringComparison.Ordinal) || !name.EndsWith(".u", StringComparison.Ordinal) || name.Length < 4) continue;
                string dn = name.Substring(2, name.Length - 4);
                string kr = "d." + dn + ".r";
                if (kr.Length > 64) continue;
                double r = d.Get(kr) ?? 0;
                double w = d.Get("d." + dn + ".w") ?? 0;
                double? u = d.Get(name);
                string right = Cap(48, sDn + Human(r * 1024, "") + sUpA + Human(w * 1024, ""), "");
                diskI += 1;
                string shown = Masked(2, "disk", diskI, dn);
                BarLine(ref p, Ucut(shown, lw), u, right, Math.Max(rw, Ulen(right)), null, lw);
            }
            int volI = 0;
            // space
            foreach (var name in d.Names)
            {
                if (!name.StartsWith("fs.", StringComparison.Ordinal) || !name.EndsWith(".size", StringComparison.Ordinal) || name.Length < 8) continue;
                string lbl = name.Substring(3, name.Length - 8);
                if (d.Get(name) is not double size) continue;
                string ku = "fs." + lbl + ".used";
                if (ku.Length > 64) continue;
                if (d.Get(ku) is not double used) continue;
                string right = Cap(40, Human(used * 1048576, "") + "/" + Human(size * 1048576, ""), "");
                volI += 1;
                string vl = Masked(2, "vol", volI, lbl);
                BarLine(ref p, Ucut(vl, lw), size > 0 ? 100 * used / size : null, right, Math.Max(rw, Ulen(right)), null, lw);
            }
            return true;
        }

        static readonly string sArrow = B.U(" → ");

        void NetPanel(ref P p, int gh)
        {
            Section(ref p, "Network");
            var d = Derive(Dir);
            int half = p.W / 2;
            int x = p.Txt(0, sDown, St.Fgc(Term.Color.Cyan));
            p.Txt(x, Human(d.Rx ?? 0, "/s", 24), St.Bold_);
            x = half;
            x += p.Txt(x, sUp, St.Fgc(Term.Color.Magenta));
            p.Txt(x, Human(d.Tx ?? 0, "/s", 24), St.Bold_);
            p.Nl();
            int nh = gh > 0 ? Math.Max(1, gh / 2) : 1;
            double top;
            if (Zoomed())
            {
                var zr = new ZSrc(Z.Rx, Z.N);
                var zt = new ZSrc(Z.Tx, Z.N);
                top = FMax(1, FMax((double)zr.Max(p.W), (double)zt.Max(p.W)));
                Graph(ref p, zr, nh, top, St.Fgc(Term.Color.Cyan));
                Graph(ref p, zt, nh, top, St.Fgc(Term.Color.Magenta));
            }
            else
            {
                top = FMax(1, FMax((double)HRx.Max(p.W), (double)HTx.Max(p.W)));
                Graph(ref p, HRx, nh, top, St.Fgc(Term.Color.Cyan));
                Graph(ref p, HTx, nh, top, St.Fgc(Term.Color.Magenta));
            }
            string line = Cap(96, "peak " + Human(top, "/s", 24), "");
            // tailscale separately
            double? tsRx = null, tsTx = null;
            foreach (var name in Dir.Names)
            {
                if (!name.StartsWith("n.", StringComparison.Ordinal) || name.Length < 6) continue;
                if (IfaceKind(name.Substring(2, name.Length - 5)) != "tailscale") continue;
                if (name.EndsWith(".rx", StringComparison.Ordinal)) tsRx = (tsRx ?? 0) + (Dir.Get(name) ?? 0) * 1024;
                if (name.EndsWith(".tx", StringComparison.Ordinal)) tsTx = (tsTx ?? 0) + (Dir.Get(name) ?? 0) * 1024;
            }
            if (tsRx != null || tsTx != null)
                line = Cap(128, line + sDot2 + VpnLabel() + " " + sDn + Human(tsRx ?? 0, "/s", 24) + sUpA + Human(tsTx ?? 0, "/s", 24), line);
            if (Zoomed())
            {
                string a = Cap(24, Sys.FmtLocal(Z.Start), "?");
                string b = Cap(24, Sys.FmtLocal(Z.End), "?");
                line = Cap(160, line + sDot2 + a.Substring(5) + sArrow + b.Substring(5) + " (" + Z.Tier + ")", line);
            }
            p.Txt(0, line, St.Dim_);
            p.Nl();
        }
    }
}
