// jobsview.zig: the TUI jobs view: live agent-coord jobs (reserved vs used
// cores, memory, GPU, power, energy) plus jobs that ended in the last 24 h.
// Data comes from the daemon's 'j' request every 2 s.
using System;
using System.Buffers.Binary;
using System.Collections.Generic;
using System.Linq;

namespace Vitals;

public static partial class Jobsview
{
    const int MaxRows = 48;

    sealed class Row
    {
        public string Lease = "";
        public string Label = "";
        public string As = "";
        public string Locks = "";
        public double Wall;
        public double ResCores;
        public double ResMem; // bytes (agent-coord "mem")
        public double? CoresNow;
        public double CoresAvg;
        public double CoresP95;
        public double? MemNow; // MiB
        public double MemPeak; // bytes
        public double? Vram; // MiB
        public double VramPeak;
        public double? Sm;
        public double SmAvg;
        public double? Watts;
        public double EWh;
        public double End;
        public float?[] Spark = new float?[60];
    }

    static readonly string Dot = B.U(" · ");
    static readonly string Loading = B.U("loading…");
    static readonly int[] SparkBlocks = { ' ', 0x2581, 0x2582, 0x2583, 0x2584, 0x2585, 0x2586, 0x2587, 0x2588 };

    public sealed class View
    {
        public ulong LastReqNs;
        readonly Row[] live = new Row[MaxRows];
        public int NLive;
        readonly Row[] done = new Row[MaxRows];
        public int NDone;
        public bool Have;
        /// Last jobs answer as received (the per-host cache keeps a copy).
        public List<byte> Raw = new();
        /// When the shown list was cached (restored from the host cache), or 0
        /// when it is fresh from the daemon.
        public long CachedAt;
        public double? Price;
        public string Currency = "$";
        /// The host is macOS: jobs are process trees.
        public bool Macos;
        /// The daemon's config turns job tracking off (info `jobs=0`).
        public bool Off;
        /// agent-coord's state.json exists on the host.
        public bool AgentCoord = true;

        public View() { }

        public void MaybeRequest(Proto.Conn cn)
        {
            ulong now = Sys.MonoNs();
            if (now - LastReqNs < 2UL * 1_000_000_000 && LastReqNs != 0) return;
            LastReqNs = now;
            Span<byte> b = stackalloc byte[13];
            BinaryPrimitives.WriteUInt32LittleEndian(b, 9);
            b[4] = (byte)'j';
            BinaryPrimitives.WriteInt64LittleEndian(b.Slice(5), Sys.Now() - 86400);
            try { cn.Send(b); } catch (ZErr) { }
        }

        /// A jobs answer from the daemon: fresh.
        public void OnJobs(string payload)
        {
            SetRaw(payload);
            CachedAt = 0;
            Parse(payload);
        }
        public void OnJobs(ReadOnlySpan<byte> payload) => OnJobs(B.FromBytes(payload));

        /// Show a cached answer saved at `saved` (marked with its age).
        public void Restore(string payload, long saved)
        {
            SetRaw(payload);
            Parse(payload);
            CachedAt = Have ? saved : 0;
        }
        public void Restore(ReadOnlySpan<byte> payload, long saved) => Restore(B.FromBytes(payload), saved);

        /// Forget the shown list (host switch): loading until an answer comes.
        public void Reset()
        {
            Have = false;
            NLive = 0;
            NDone = 0;
            CachedAt = 0;
            Raw.Clear();
            LastReqNs = 0;
        }

        void SetRaw(string payload)
        {
            Raw.Clear();
            Raw.AddRange(B.ToBytes(payload));
        }

        void Parse(string payload)
        {
            var val = Json.Parse(payload);
            if (val == null || val.K != Json.Kind.Object) return;
            AgentCoord = val.Obj!.TryGetValue("agent_coord", out var ac) ? !(ac.K == Json.Kind.Bool && !ac.Bool) : true;
            NLive = Fill(live, Get(val, "live"));
            NDone = Fill(done, Get(val, "done"));
            // most recent first (std.mem.sort is stable: so is OrderBy)
            var d = done.Take(NDone).OrderByDescending(r => r.End).ToArray();
            d.CopyTo(done, 0);
            var l = live.Take(NLive).OrderByDescending(r => r.Watts ?? 0).ToArray();
            l.CopyTo(live, 0);
            Have = true;
        }

        static Json.Value? Get(Json.Value? o, string key)
        {
            if (o == null || o.K != Json.Kind.Object) return null;
            return o.Obj!.TryGetValue(key, out var v) ? v : null;
        }

        static int Fill(Row[] rows, Json.Value? arr)
        {
            if (arr == null || arr.K != Json.Kind.Array) return 0;
            int n = 0;
            foreach (var o in arr.Arr!)
            {
                if (o.K != Json.Kind.Object || n == MaxRows) continue;
                var r = new Row
                {
                    Lease = Str(Get(o, "lease")),
                    Label = Str(Get(o, "label")),
                    As = Str(Get(o, "as")),
                    Locks = Str(Get(o, "locks")),
                    Wall = Num(Get(o, "wall")) ?? 0,
                    ResCores = Num(Get(o, "res_cores")) ?? 0,
                    ResMem = Num(Get(o, "res_mem")) ?? 0,
                    CoresAvg = Num(Get(o, "cores_avg")) ?? 0,
                    CoresP95 = Num(Get(o, "cores_p95")) ?? 0,
                    MemPeak = Num(Get(o, "mem_peak")) ?? 0,
                    VramPeak = Num(Get(o, "vram_peak")) ?? 0,
                    SmAvg = Num(Get(o, "sm_avg")) ?? 0,
                    EWh = Num(Get(o, "e_wh")) ?? 0,
                    End = Num(Get(o, "end")) ?? 0,
                };
                var nw = Get(o, "now");
                if (nw != null && nw.K == Json.Kind.Object)
                {
                    r.CoresNow = Num(Get(nw, "cpu"));
                    r.MemNow = Num(Get(nw, "mem"));
                    r.Vram = Num(Get(nw, "vram"));
                    r.Sm = Num(Get(nw, "sm"));
                    r.Watts = Num(Get(nw, "w"));
                }
                var sp = Get(o, "spark");
                if (sp != null && sp.K == Json.Kind.Array)
                {
                    for (int i = 0; i < sp.Arr!.Count; i++)
                    {
                        if (i >= r.Spark.Length) break;
                        r.Spark[i] = Num(sp.Arr[i]) is double f ? (float)f : null;
                    }
                }
                rows[n] = r;
                n++;
            }
            return n;
        }

        static string Str(Json.Value? x) => x != null && x.K == Json.Kind.String ? x.Str! : "";

        static double? Num(Json.Value? x)
        {
            if (x == null) return null;
            return x.K switch
            {
                Json.Kind.Integer => (double)x.Int,
                Json.Kind.Float => x.Flt,
                Json.Kind.NumberString => B.ParseF64(x.Str!),
                _ => null,
            };
        }

        static string Dur(double sIn)
        {
            // sys.clampUsize(s_in, maxInt(u64))
            ulong s;
            if (double.IsNaN(sIn) || sIn <= 0) s = 0;
            else if (sIn >= 18446744073709551615.0) s = ulong.MaxValue;
            else s = (ulong)sIn;
            if (s < 3600) return Z.D(s / 60) + "m" + Z.D0((long)(s % 60), 2) + "s";
            if (s < 86400) return Z.D(s / 3600) + "h" + Z.D0((long)(s % 3600 / 60), 2) + "m";
            return Z.D(s / 86400) + "d" + Z.D0((long)(s % 86400 / 3600), 2) + "h";
        }

        static string Name(Row r) => r.Label.Length > 0 ? r.Label : r.Lease;

        /// std.fmt.bufPrint into a `cap`-byte buffer, `catch ""`.
        static string Cap(int cap, string s) => s.Length > cap ? "" : s;

        static string Human(int cap, double n, string suffix) => Tui.Human(n, suffix, cap);
        static string WattsStr(int cap, double w) => Tui.WattsStr(w, cap);

        /// `tracked`: null while the host's info is unknown, false when its daemon
        /// does not track agent-coord jobs (`jobs = false`: `off`, or an older daemon).
        public void Draw(Term.Screen s, string host, bool connected, bool? tracked)
        {
            int y = 0;
            s.Text(0, y, host, Term.Style.Bold_, s.W);
            string title = Dot + "jobs";
            int hw = Tui.Ulen(host); // columns, not bytes
            int tx = hw + s.Text(hw, y, title, Term.Style.Dim_, Math.Max(0, s.W - hw));
            if (CachedAt != 0 && Have)
            {
                long age = Math.Max(0, Sys.Now() - CachedAt);
                s.Text(tx, y, Cap(48, Dot + "cached " + Z.D(age) + "s ago"), Term.Style.Dim_, Math.Max(0, s.W - tx));
            }
            y += 1;
            if (!connected)
            {
                s.Text(0, y + 1, "jobs need a daemon (vitals daemon)", Term.Style.Dim_, s.W);
                return;
            }
            if (tracked == null)
            {
                s.Text(0, y + 1, Loading, Term.Style.Dim_, s.W);
                return;
            }
            if (!tracked.Value)
            {
                s.Text(0, y + 1, Off ? Jobs.MsgOff : Jobs.MsgOld, Term.Style.Dim_, s.W);
                return;
            }
            if (!Have)
            {
                s.Text(0, y + 1, Loading, Term.Style.Dim_, s.W);
                return;
            }
            int w = s.W;
            // live jobs: two lines each
            s.Repeat(0, y, 0x2500, w, Term.Style.Dim_);
            s.Text(2, y, " running " + Z.D(NLive) + " ", Term.Style.Bold_, w);
            y += 1;
            if (NLive == 0)
            {
                s.Text(0, y, AgentCoord ? "no agent-coord jobs running" : Jobs.MsgNoAgentCoord, Term.Style.Dim_, w);
                y += 1;
            }
            int nameW = Math.Min(28, w / 4);
            for (int ri = 0; ri < NLive; ri++)
            {
                var r = live[ri];
                if (y + 2 >= s.H) break;
                s.Text(0, y, Name(r), Term.Style.Bold_, nameW);
                int x = nameW + 1;
                string who = Sys.FmtCut(256, r.As + " " + r.Lease);
                s.Text(x, y, who, Term.Style.Dim_, Math.Max(0, w - x));
                string wall = Dur(r.Wall);
                if (w > wall.Length) s.Text(w - wall.Length, y, wall, Term.Style.Dim_, wall.Length);
                y += 1;
                // cores: used/reserved bar + sparkline
                double cn = r.CoresNow ?? 0;
                double? pct = r.ResCores > 0 ? cn / r.ResCores * 100 : null;
                string head = Cap(256, "CPU " + B.PadL(Z.D(cn, 2), 5) + "/" + B.PadR(Z.D(r.ResCores, 1), 4));
                x = s.Text(0, y, head, Tui.PctColor(pct), w);
                x += 1;
                int sw = Math.Min(30, w / 4);
                float top = (float)Math.Max(r.ResCores, 1);
                foreach (var p in r.Spark) if (p is float q) top = ZMaxF(top, q);
                for (int i = 0; i < sw; i++)
                {
                    int idx = r.Spark.Length - sw + i;
                    if (r.Spark[idx] is not float val) continue;
                    float lv = MathF.Round(val / top * 8, MidpointRounding.AwayFromZero);
                    int lvl = (int)Sys.ClampUsize(lv, 8);
                    var sty = r.ResCores > 0 && val > r.ResCores * 1.05 ? Term.Style.Fgc(Term.Color.Red) : Term.Style.Fgc(Term.Color.Cyan);
                    s.Put(x + i, y, SparkBlocks[lvl], sty);
                }
                x += sw + 2;
                string mem = Cap(256, "mem " + Human(16, (r.MemNow ?? 0) * 1024 * 1024, "") + " pk " + Human(16, r.MemPeak, "") + "/" +
                    (r.ResMem > 0 ? Human(16, r.ResMem, "") : "-"));
                x += s.Text(x, y, mem, Term.Style.Plain, Math.Max(0, w - x)) + 2;
                if (r.Vram != null || r.VramPeak > 0)
                {
                    string g = Cap(256, "GPU " + Z.D(r.Sm ?? 0, 0) + "% " + Human(16, (r.Vram ?? 0) * 1024 * 1024, ""));
                    x += s.Text(x, y, g, Tui.PctColor(r.Sm), Math.Max(0, w - x)) + 2;
                }
                string pw = Cap(256, (r.Watts is double wv ? WattsStr(16, wv) : "n/a") + " " + Z.D(r.EWh, 1) + "Wh" + CostStr(r.EWh));
                if (w > x + pw.Length) s.Text(w - pw.Length, y, pw, Term.Style.Fgc(Term.Color.Yellow), pw.Length);
                else s.Text(x, y, pw, Term.Style.Fgc(Term.Color.Yellow), Math.Max(0, w - x));
                y += 1;
            }
            // finished jobs: one line each
            if (y + 2 < s.H)
            {
                s.Repeat(0, y, 0x2500, w, Term.Style.Dim_);
                s.Text(2, y, " ended in 24h: " + Z.D(NDone) + " ", Term.Style.Bold_, w);
                y += 1;
            }
            for (int ri = 0; ri < NDone; ri++)
            {
                var r = done[ri];
                if (y + 1 >= s.H) break;
                s.Text(0, y, Name(r), Term.Style.Plain, nameW);
                var tm = Sys.LocalTm(Sys.SatI64(r.End));
                string line = Cap(256, Z.D0(tm.hour, 2) + ":" + Z.D0(tm.min, 2) + " " + B.PadL(Dur(r.Wall), 7) + " cores " + Z.D(r.CoresAvg, 1) + "/" +
                    Z.D(r.ResCores, 1) + " p95 " + Z.D(r.CoresP95, 1) + "  pk " + Human(16, r.MemPeak, "") + "  " + Z.D(r.EWh, 1) + "Wh" + CostStr(r.EWh));
                bool over = r.ResCores > 0 && r.CoresP95 > r.ResCores * 1.1;
                s.Text(nameW + 1, y, line, over ? Term.Style.Fgc(Term.Color.Yellow) : Term.Style.Dim_, Math.Max(0, w - (nameW + 1)));
                y += 1;
            }
            string foot = Macos
                ? B.U("j back · q quits · cores used/reserved · energy measured per process · pressure, GPU n/a")
                : B.U("j back · q quits · cores used/reserved · energy apportioned by CPU share and GPU SM");
            s.Text(0, s.H - 1, foot, Term.Style.Dim_, w);
        }

        /// Zig @max on floats: a NaN operand yields the other one.
        static float ZMaxF(float a, float b) => float.IsNaN(a) ? b : float.IsNaN(b) ? a : Math.Max(a, b);

        string CostStr(double wh)
        {
            if (Price is not double p) return "";
            return Cap(32, " " + Currency + Z.D(wh / 1000 * p, 2));
        }
    }

    // ---------------------------------------------------------------- JSON
    // std.json.parseFromSliceLeaky(std.json.Value, ...) with its defaults:
    // strict RFC 8259 grammar, well-formed UTF-8 only, no unpaired surrogate
    // escapes, duplicate object keys are an error, numbers that look like
    // integers become i64 (number_string on overflow), others f64 (number_string
    // when not finite), nothing but whitespace after the value. Iterative, so
    // deep nesting cannot overflow the stack (Zig keeps its stack on the heap).
    internal static class Json
    {
        public enum Kind { Null, Bool, Integer, Float, NumberString, String, Array, Object }

        public sealed class Value
        {
            public Kind K;
            public bool Bool;
            public long Int;
            public double Flt;
            public string? Str;
            public List<Value>? Arr;
            public Dictionary<string, Value>? Obj;
        }

        sealed class Fail : Exception { }

        public static Value? Parse(string s)
        {
            // invalid UTF-8 is a syntax error inside strings and outside them
            if (!IsUtf8(s)) return null;
            try { return Run(s); }
            catch (Fail) { return null; }
        }

        static bool IsUtf8(string s)
        {
            var b = B.ToBytes(s);
            return System.Text.Unicode.Utf8.IsValid(b);
        }

        static Value Run(string s)
        {
            int i = 0;
            var stack = new List<(Value cont, string? key)>();
            while (true)
            {
                Ws(s, ref i);
                if (i >= s.Length) throw new Fail();
                Value v;
                char ch = s[i];
                if (ch == '{')
                {
                    i++;
                    Ws(s, ref i);
                    var o = new Value { K = Kind.Object, Obj = new Dictionary<string, Value>(StringComparer.Ordinal) };
                    if (i < s.Length && s[i] == '}')
                    {
                        i++;
                        v = o;
                    }
                    else
                    {
                        string key = Key(s, ref i);
                        stack.Add((o, key));
                        continue;
                    }
                }
                else if (ch == '[')
                {
                    i++;
                    Ws(s, ref i);
                    var a = new Value { K = Kind.Array, Arr = new List<Value>() };
                    if (i < s.Length && s[i] == ']')
                    {
                        i++;
                        v = a;
                    }
                    else
                    {
                        stack.Add((a, null));
                        continue;
                    }
                }
                else v = Scalar(s, ref i);
                // a complete value: into its container, closing what ends here
                while (true)
                {
                    if (stack.Count == 0)
                    {
                        Ws(s, ref i);
                        if (i != s.Length) throw new Fail();
                        return v;
                    }
                    var (cont, key) = stack[^1];
                    if (cont.K == Kind.Object)
                    {
                        if (cont.Obj!.ContainsKey(key!)) throw new Fail(); // DuplicateField
                        cont.Obj[key!] = v;
                        Ws(s, ref i);
                        if (i < s.Length && s[i] == ',')
                        {
                            i++;
                            Ws(s, ref i);
                            stack[^1] = (cont, Key(s, ref i));
                            break;
                        }
                        if (i < s.Length && s[i] == '}')
                        {
                            i++;
                            stack.RemoveAt(stack.Count - 1);
                            v = cont;
                            continue;
                        }
                        throw new Fail();
                    }
                    cont.Arr!.Add(v);
                    Ws(s, ref i);
                    if (i < s.Length && s[i] == ',')
                    {
                        i++;
                        break;
                    }
                    if (i < s.Length && s[i] == ']')
                    {
                        i++;
                        stack.RemoveAt(stack.Count - 1);
                        v = cont;
                        continue;
                    }
                    throw new Fail();
                }
            }
        }

        static void Ws(string s, ref int i)
        {
            while (i < s.Length && (s[i] == ' ' || s[i] == '\t' || s[i] == '\n' || s[i] == '\r')) i++;
        }

        /// `"key"` then `:` (whitespace around both).
        static string Key(string s, ref int i)
        {
            if (i >= s.Length || s[i] != '"') throw new Fail();
            string k = Str(s, ref i);
            Ws(s, ref i);
            if (i >= s.Length || s[i] != ':') throw new Fail();
            i++;
            return k;
        }

        static Value Scalar(string s, ref int i)
        {
            char ch = s[i];
            if (ch == '"') return new Value { K = Kind.String, Str = Str(s, ref i) };
            if (Lit(s, ref i, "true")) return new Value { K = Kind.Bool, Bool = true };
            if (Lit(s, ref i, "false")) return new Value { K = Kind.Bool, Bool = false };
            if (Lit(s, ref i, "null")) return new Value { K = Kind.Null };
            if (ch == '-' || B.IsDigit(ch)) return Number(s, ref i);
            throw new Fail();
        }

        static bool Lit(string s, ref int i, string w)
        {
            if (string.CompareOrdinal(s, i, w, 0, w.Length) != 0 || i + w.Length > s.Length) return false;
            i += w.Length;
            return true;
        }

        static Value Number(string s, ref int i)
        {
            int st = i;
            if (s[i] == '-') i++;
            if (i >= s.Length) throw new Fail();
            if (s[i] == '0') i++;
            else if (s[i] >= '1' && s[i] <= '9') { while (i < s.Length && B.IsDigit(s[i])) i++; }
            else throw new Fail();
            if (i < s.Length && s[i] == '.')
            {
                i++;
                if (i >= s.Length || !B.IsDigit(s[i])) throw new Fail();
                while (i < s.Length && B.IsDigit(s[i])) i++;
            }
            if (i < s.Length && (s[i] == 'e' || s[i] == 'E'))
            {
                i++;
                if (i < s.Length && (s[i] == '+' || s[i] == '-')) i++;
                if (i >= s.Length || !B.IsDigit(s[i])) throw new Fail();
                while (i < s.Length && B.IsDigit(s[i])) i++;
            }
            string t = s.Substring(st, i - st);
            // Value.parseFromNumberSlice
            bool intLike = t != "-0" && t.IndexOfAny(new[] { '.', 'e', 'E' }) < 0;
            if (!intLike)
            {
                double f = B.ParseF64(t) ?? throw new Fail();
                if (double.IsFinite(f)) return new Value { K = Kind.Float, Flt = f };
                return new Value { K = Kind.NumberString, Str = t };
            }
            if (B.ParseI64(t) is long n) return new Value { K = Kind.Integer, Int = n };
            return new Value { K = Kind.NumberString, Str = t };
        }

        static int Hex4(string s, int i)
        {
            if (i + 4 > s.Length) throw new Fail();
            int v = 0;
            for (int k = 0; k < 4; k++)
            {
                char c = s[i + k];
                int d = c >= '0' && c <= '9' ? c - '0' : c >= 'a' && c <= 'f' ? c - 'a' + 10 : c >= 'A' && c <= 'F' ? c - 'A' + 10 : -1;
                if (d < 0) throw new Fail();
                v = v * 16 + d;
            }
            return v;
        }

        static string Str(string s, ref int i)
        {
            i++; // opening quote
            var sb = new System.Text.StringBuilder();
            while (true)
            {
                if (i >= s.Length) throw new Fail();
                char c = s[i];
                if (c == '"')
                {
                    i++;
                    return sb.ToString();
                }
                if (c < 0x20) throw new Fail();
                if (c != '\\')
                {
                    sb.Append(c);
                    i++;
                    continue;
                }
                i++;
                if (i >= s.Length) throw new Fail();
                char e = s[i++];
                switch (e)
                {
                    case '"': sb.Append('"'); break;
                    case '\\': sb.Append('\\'); break;
                    case '/': sb.Append('/'); break;
                    case 'b': sb.Append('\b'); break;
                    case 'f': sb.Append('\f'); break;
                    case 'n': sb.Append('\n'); break;
                    case 'r': sb.Append('\r'); break;
                    case 't': sb.Append('\t'); break;
                    case 'u':
                        {
                            int cp = Hex4(s, i);
                            i += 4;
                            if (cp >= 0xDC00 && cp <= 0xDFFF) throw new Fail(); // unexpected low half
                            if (cp >= 0xD800 && cp <= 0xDBFF)
                            {
                                if (i + 1 >= s.Length || s[i] != '\\' || s[i + 1] != 'u') throw new Fail();
                                int lo = Hex4(s, i + 2);
                                if (lo < 0xDC00 || lo > 0xDFFF) throw new Fail();
                                i += 6;
                                cp = 0x10000 + ((cp - 0xD800) << 10) + (lo - 0xDC00);
                            }
                            sb.Append(B.U(char.ConvertFromUtf32(cp)));
                            break;
                        }
                    default: throw new Fail();
                }
            }
        }
    }
}
