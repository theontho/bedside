// sensors.zig: sensor list for the sensors panel: every temperature, fan,
// voltage, current and power reading the host exposes, grouped, plus
// battery details. Text format: docs/PROTOCOL.md (`n` / `N`).
using System;
using System.Collections.Generic;

namespace Vitals;

public static unsafe partial class Sensors
{
    /// Group order for display. Unknown groups sort last.
    public static readonly string[] Groups = { "cpu", "gpu", "soc", "memory", "drives", "battery", "fans", "board", "power", "other", "voltage", "current" };

    public static int GroupRank(string g)
    {
        for (int i = 0; i < Groups.Length; i++) if (Groups[i] == g) return i;
        return Groups.Length;
    }

    public sealed class Entry
    {
        public string Group = "";
        public string Label = "";
        /// C rpm V A W % mAh min cycles, or "" (count or text)
        public string Unit = "";
        public double? Value;
        /// upper bound for a meter: fan max rpm, critical temperature, design capacity
        public double? Max;
        /// non-numeric value (battery state)
        public string Text = "";
    }

    static void Field(Codec.Buf output, string s)
    {
        foreach (char ch in s) output.Byte((byte)(ch == '\t' || ch == '\n' || ch == '\r' ? ' ' : ch));
    }

    static string FmtVal(string unit, double v)
    {
        // bufPrint into 48 bytes; "-" when it does not fit
        string s;
        if (unit == "V" || unit == "A") s = Z.D(v, 3);
        else if (unit == "W" || unit == "C") s = Z.D(v, 2);
        else s = Z.D(v, 0);
        return s.Length > 48 ? "-" : s;
    }

    /// group TAB label TAB unit TAB value [TAB max]
    public static void WriteRow(Codec.Buf output, string group, string label, string unit, double? value, double? max)
    {
        if (value is not double v) return;
        if (!double.IsFinite(v)) return;
        Field(output, group);
        output.Byte((byte)'\t');
        Field(output, label);
        output.Byte((byte)'\t');
        Field(output, unit);
        output.Byte((byte)'\t');
        output.Text(FmtVal(unit, v));
        if (max is double m && double.IsFinite(m) && m > 0)
        {
            output.Byte((byte)'\t');
            output.Text(FmtVal(unit, m));
        }
        output.Byte((byte)'\n');
    }

    /// A text value (unit empty): "battery TAB State TAB TAB charging".
    public static void WriteText(Codec.Buf output, string group, string label, string text)
    {
        Field(output, group);
        output.Byte((byte)'\t');
        Field(output, label);
        output.Text("\t\t");
        Field(output, text);
        output.Byte((byte)'\n');
    }

    /// Parse an `N` payload: `key=value` header lines up to an empty line, then rows.
    public static int Parse(string text, Entry[] rows)
    {
        var lines = text.Split('\n');
        int li = 0;
        while (li < lines.Length) if (lines[li++].Length == 0) break;
        int n = 0;
        while (li < lines.Length)
        {
            string line = lines[li++];
            if (n == rows.Length) break;
            if (line.Length == 0) continue;
            var f = line.Split('\t');
            if (f.Length < 4) continue;
            var e = new Entry { Group = f[0], Label = f[1], Unit = f[2] };
            string v = f[3];
            double? x = B.ParseF64(v);
            e.Value = x is double d && double.IsFinite(d) ? d : null;
            if (e.Value == null) e.Text = v;
            if (f.Length > 4) e.Max = B.ParseF64(f[4]);
            rows[n] = e;
            n++;
        }
        return n;
    }

    // ------------------------------------------------------------ battery

    /// Battery details (macOS AppleSmartBattery, Linux power_supply).
    public sealed class Battery
    {
        public double? Pct;
        /// charging, discharging, full, not charging, on AC
        public string State = "";
        public double? Cycles;
        public double? DesignCycles;
        /// % of design capacity
        public double? Health;
        public double? FullMah;
        public double? DesignMah;
        public double? FullWh;
        public double? DesignWh;
        /// + charging, - discharging
        public double? Watts;
        public double? Volts;
        public double? Amps;
        public double? Temp;
        /// to empty (discharging) or to full (charging)
        public double? Minutes;
        public double? AdapterW;

        public void Write(Codec.Buf output)
        {
            const string g = "battery";
            WriteRow(output, g, "Charge", "%", Pct, 100);
            if (State.Length > 0) WriteText(output, g, "State", State);
            WriteRow(output, g, "Health", "%", Health, 100);
            WriteRow(output, g, "Cycles", "cycles", Cycles, DesignCycles);
            WriteRow(output, g, "Full charge", "mAh", FullMah, DesignMah);
            WriteRow(output, g, "Full charge", "Wh", FullWh, DesignWh);
            WriteRow(output, g, "Power", "W", Watts, null);
            WriteRow(output, g, "Voltage", "V", Volts, null);
            WriteRow(output, g, "Current", "A", Amps, null);
            WriteRow(output, g, "Temperature", "C", Temp, null);
            WriteRow(output, g, Watts is double w && w > 0 ? "Time to full" : "Time left", "min", Minutes, null);
            WriteRow(output, g, "Adapter", "W", AdapterW, null);
        }
    }

    static double? Div(double? x, double d) => x is double y ? y / d : null;

    /// Linux /sys/class/power_supply/<BAT>/uevent (POWER_SUPPLY_* lines).
    public static Battery ParseUevent(string text)
    {
        var b = new Battery();
        string st = "";
        double? enNow = null, chNow = null, cur = null, pw = null;
        foreach (var line in text.Split('\n'))
        {
            int eq = line.IndexOf('=');
            if (eq < 0) continue;
            if (!B.StartsWith(line, "POWER_SUPPLY_")) continue;
            if (eq < "POWER_SUPPLY_".Length) continue; // Zig would panic on the slice; cannot happen (prefix has no '=')
            string k = line.Substring("POWER_SUPPLY_".Length, eq - "POWER_SUPPLY_".Length);
            string v = line.Substring(eq + 1);
            double? x = B.ParseF64(v);
            switch (k)
            {
                case "STATUS": st = v; break;
                case "CAPACITY": b.Pct = x; break;
                case "CYCLE_COUNT": b.Cycles = x; break;
                case "ENERGY_FULL": b.FullWh = Div(x, 1e6); break;
                case "ENERGY_FULL_DESIGN": b.DesignWh = Div(x, 1e6); break;
                case "ENERGY_NOW": enNow = Div(x, 1e6); break;
                case "CHARGE_FULL": b.FullMah = Div(x, 1e3); break;
                case "CHARGE_FULL_DESIGN": b.DesignMah = Div(x, 1e3); break;
                case "CHARGE_NOW": chNow = Div(x, 1e3); break;
                case "POWER_NOW": pw = Div(x, 1e6); break;
                case "CURRENT_NOW": cur = Div(x, 1e6); break;
                case "VOLTAGE_NOW": b.Volts = Div(x, 1e6); break;
                case "TEMP": b.Temp = Div(x, 10); break;
            }
        }
        b.State = st switch
        {
            "Charging" => "charging",
            "Discharging" => "discharging",
            "Full" => "full",
            "Not charging" => "not charging",
            _ => "",
        };
        double sign = b.State == "discharging" ? -1 : 1;
        if (pw == null && cur is double a0 && b.Volts is double v0) pw = a0 * v0;
        if (pw is double p) b.Watts = sign * Math.Abs(p);
        if (cur is double a1) b.Amps = sign * Math.Abs(a1);
        if (b.FullWh != null && b.DesignWh != null && b.DesignWh.Value > 0) b.Health = 100 * b.FullWh.Value / b.DesignWh.Value;
        else if (b.FullMah != null && b.DesignMah != null && b.DesignMah.Value > 0) b.Health = 100 * b.FullMah.Value / b.DesignMah.Value;
        // time left from energy (or charge) and the current draw
        if (b.Watts is double w && Math.Abs(w) > 0.05)
        {
            if (enNow is double e)
            {
                double full = b.FullWh ?? e;
                b.Minutes = 60 * (w < 0 ? e : Math.Max(full - e, 0)) / Math.Abs(w);
            }
            else if (chNow is double q && b.Amps is double a && Math.Abs(a) > 0.001)
            {
                double full = b.FullMah ?? q;
                b.Minutes = 60 * (a < 0 ? q : Math.Max(full - q, 0)) / 1000 / Math.Abs(a);
            }
        }
        if (b.State.Length == 0 && b.Pct == null) return new Battery();
        return b;
    }

    // ------------------------------------------------------------ Linux hwmon

    /// Group of an hwmon chip by its driver name.
    public static string ChipGroup(string name)
    {
        bool sw(string p) => B.StartsWith(name, p);
        if (name == "k10temp" || name == "zenpower" || name == "coretemp" || name == "cpu_thermal" || sw("x86_pkg")) return "cpu";
        if (name == "amdgpu" || name == "radeon" || name == "nouveau" || name == "i915" || name == "xe") return "gpu";
        if (name == "nvme" || name == "drivetemp") return "drives";
        if (name == "spd5118" || name == "jc42") return "memory";
        if (sw("BAT") || name == "battery") return "battery";
        if (sw("nct") || sw("it8") || sw("w83") || sw("f71") || sw("asus") ||
            name == "gigabyte_wmi" || name == "dell_smm" || name == "thinkpad" || sw("applesmc")) return "board";
        return "other";
    }

    /// Motherboard (Super I/O, WMI, EC) temperatures make up `t.board`.
    public static bool IsBoardChip(string name) => ChipGroup(name) == "board";

    public enum Kind { Temp, Fan, In, Curr, Power }
    static readonly string[] KindPrefix = { "temp", "fan", "in", "curr", "power" };
    static readonly string[] KindUnit = { "C", "rpm", "V", "A", "W" };
    static readonly double[] KindDiv = { 1000, 1, 1000, 1000, 1e6 };

    /// "temp3_input" -> (temp, 3); also power1_average.
    public static (Kind Kind, uint N)? HwmonFile(string name)
    {
        int us = name.IndexOf('_');
        if (us < 0) return null;
        string suffix = name.Substring(us + 1);
        if (suffix != "input" && suffix != "average") return null;
        for (int k = 0; k < KindPrefix.Length; k++)
        {
            string p = KindPrefix[k];
            if (!B.StartsWith(name, p)) continue;
            if (us < p.Length) continue; // cannot happen: no prefix holds '_'
            string digits = name.Substring(p.Length, us - p.Length);
            if (digits.Length == 0) continue;
            if (B.ParseU32(digits) is not uint n) continue;
            var kind = (Kind)k;
            // power: prefer *_input, *_average only when no input exists (checked by the caller)
            if (suffix != "input" && kind != Kind.Power) return null;
            return (kind, n);
        }
        return null;
    }

    /// A plausible reading (absent sensors report 0, -273 or huge values).
    public static bool Plausible(Kind kind, double v) => kind switch
    {
        Kind.Temp => v > -40 && v < 200 && v != 0,
        Kind.Fan => v >= 0 && v < 30000,
        Kind.In => v > -100 && v < 1000,
        Kind.Curr => v > -1000 && v < 1000,
        _ => v >= 0 && v < 5000,
    };

    public sealed class Item
    {
        public int Fd;
        public Kind Kind;
        public string Group = "";
        public string Label = "";
        public double? Max;
        /// nvme / drivetemp: device commands, every 10 s
        public bool Slow;
        public bool Board;
        /// read periodically by the collector (t.board, fan.N)
        public bool Stored;
        public double? Value;
        public string LabelStr() => Label;
    }

    [System.Runtime.InteropServices.LibraryImport("libc", SetLastError = true)]
    private static partial nint readlink(byte* path, byte* buf, nuint size);

    /// readlink into a `cap`-byte buffer (the result is cut to cap, as Zig's).
    public static string? Readlink(string path, int cap)
    {
        var z = Libc.Z(path);
        var buf = new byte[cap];
        nint n;
        fixed (byte* p = z)
        fixed (byte* b = buf)
            n = readlink(p, b, (nuint)cap);
        if (n <= 0) return null;
        return B.FromBytes(buf, 0, (int)n);
    }

    /// Stable insertion sort (std.mem.sort is stable).
    internal static void StableSort<TV>(List<TV> xs, Func<TV, TV, bool> lt)
    {
        for (int i = 1; i < xs.Count; i++)
        {
            var x = xs[i];
            int j = i;
            while (j > 0 && lt(x, xs[j - 1]))
            {
                xs[j] = xs[j - 1];
                j--;
            }
            xs[j] = x;
        }
    }

    static string Cut(string s, int n) => s.Length <= n ? s : s.Substring(0, n);

    /// Every hwmon reading (Linux), re-scanned every 60 s, read on demand at
    /// most every 2 s (drive sensors every 10 s).
    public sealed class Hwmon : IDisposable
    {
        public string Root = "/sys/class/hwmon";
        public List<Item> Items = new();
        public ulong ScanNs;
        public ulong ReadNs;
        public ulong SlowNs;

        public void Dispose() => CloseAll();

        void CloseAll()
        {
            foreach (var it in Items) Sys.Close(it.Fd);
            Items.Clear();
        }

        public void Scan()
        {
            CloseAll();
            var ents = Sys.ListDir(Root);
            if (ents == null) return;
            var names = new List<string>();
            foreach (var hw in ents)
            {
                if (names.Count == 64) break;
                // names[nn] is [16]u8 holding at most 15 bytes and a NUL: a NUL
                // inside the name ends it early, as sliceTo does
                string k = Cut(hw, 15);
                int nul = k.IndexOf('\0');
                names.Add(nul >= 0 ? k.Substring(0, nul) : k);
            }
            // hwmonN in numeric order, so the list order is stable
            StableSort(names, (x, y) => x.Length != y.Length ? x.Length < y.Length : B.Less(x, y));
            foreach (var nb in names) ScanChip(nb);
        }

        void ScanChip(string hw)
        {
            string namePath = Root + "/" + hw + "/name";
            if (namePath.Length + 1 > 512) return;
            string? chipRaw = Sys.ReadSmall(namePath, 64);
            if (chipRaw == null) return;
            string chip = Cut(chipRaw, 64);
            string group = ChipGroup(chip);
            // a drive's sensors are named after the drive (nvme0, sda)
            if (chip == "nvme")
            {
                string dl = Root + "/" + hw + "/device";
                if (dl.Length + 1 > 512) return;
                if (Readlink(dl, 256) is string t)
                {
                    string bse = t.Substring(t.LastIndexOf('/') + 1);
                    if (B.StartsWith(bse, "nvme")) chip = Cut(bse, 64);
                }
            }
            else if (chip == "drivetemp")
            {
                string bdir = Root + "/" + hw + "/device/block";
                if (bdir.Length > 512) return;
                var bi = Sys.ListDir(bdir);
                if (bi != null && bi.Count > 0) chip = Cut(bi[0], 64);
            }
            string dir = Root + "/" + hw;
            if (dir.Length > 512) return;
            var files = new List<string>();
            var di = Sys.ListDir(dir);
            if (di != null)
            {
                foreach (var f in di)
                {
                    if (files.Count == 128 || f.Length >= 24 || HwmonFile(f) == null) continue;
                    files.Add(f);
                }
            }
            StableSort(files, (a, b) =>
            {
                var fa = HwmonFile(a)!.Value;
                var fb = HwmonFile(b)!.Value;
                if (fa.Kind != fb.Kind) return fa.Kind < fb.Kind;
                if (fa.N != fb.N) return fa.N < fb.N;
                // *_input before *_average
                return B.EndsWith(a, "_input") && !B.EndsWith(b, "_input");
            });
            for (int fi = 0; fi < files.Count; fi++)
            {
                string f = files[fi];
                var hf = HwmonFile(f)!.Value;
                // power: skip *_average when *_input of the same sensor exists
                if (hf.Kind == Kind.Power && B.EndsWith(f, "_average") && fi > 0)
                {
                    if (HwmonFile(files[fi - 1]) is var pf && pf != null && pf.Value.Kind == Kind.Power && pf.Value.N == hf.N) continue;
                }
                string fpath = dir + "/" + f;
                if (fpath.Length + 1 > 512) continue;
                int fd = Sys.TryOpenRead(fpath);
                if (fd < 0) continue;
                string igroup = hf.Kind == Kind.Fan && group != "gpu" ? "fans" : hf.Kind switch
                {
                    Kind.In => group == "gpu" ? group : "voltage",
                    Kind.Curr => group == "gpu" ? group : "current",
                    _ => group,
                };
                var item = new Item { Fd = fd, Kind = hf.Kind, Group = igroup };
                item.Board = group == "board" && hf.Kind == Kind.Temp;
                item.Slow = group == "drives";
                item.Stored = item.Board || (hf.Kind == Kind.Fan && item.Group == "fans");
                string pre = KindPrefix[(int)hf.Kind];
                string lpath = dir + "/" + pre + Z.D(hf.N) + "_label";
                string? lab = lpath.Length + 1 > 512 ? null : Sys.ReadSmall(lpath, 64);
                string text;
                if (lab != null)
                {
                    if (lab.Length > 0)
                    {
                        string t = chip + " " + lab;
                        text = t.Length > 64 ? chip : t;
                    }
                    else text = chip;
                }
                else
                {
                    string t = chip + " " + pre + Z.D(hf.N);
                    text = t.Length > 64 ? chip : t;
                }
                item.Label = Sys.Utf8Prefix(text, 64);
                double div = KindDiv[(int)hf.Kind];
                string maxName = hf.Kind switch
                {
                    Kind.Temp => "crit",
                    Kind.Power => "cap",
                    _ => "max",
                };
                string mpath = dir + "/" + pre + Z.D(hf.N) + "_" + maxName;
                if (mpath.Length + 1 <= 512 && Sys.ReadSmall(mpath, 32) is string ms)
                {
                    if (B.ParseF64(ms) is double m && m > 0) item.Max = m / div;
                }
                Items.Add(item);
            }
        }

        /// Read every item for the panel (scan first if needed), at most every
        /// 2 s; drive sensors (device commands) at most every 10 s.
        public void RefreshAll(ulong nowNs)
        {
            if (ScanNs == 0)
            {
                Scan();
                ScanNs = nowNs;
            }
            if (ReadNs != 0 && nowNs - ReadNs < 2_000_000_000UL) return;
            ReadNs = nowNs;
            bool slow = SlowNs == 0 || nowNs - SlowNs >= 10_000_000_000UL;
            if (slow) SlowNs = nowNs;
            foreach (var it in Items)
            {
                if (it.Slow && !slow && it.Value != null) continue;
                ReadItem(it);
            }
        }

        /// Read only the items kept as series (board temperatures, fans).
        public void RefreshStored(ulong nowNs)
        {
            _ = nowNs;
            foreach (var it in Items) if (it.Stored) ReadItem(it);
        }

        public double? ValueAt(int i) => i < Items.Count ? Items[i].Value : null;

        [ThreadStatic] static byte[]? rbuf;

        static void ReadItem(Item it)
        {
            var rb = rbuf ??= new byte[32];
            // a sysfs attribute is one show(): a single read gets all of it
            int n;
            try { n = Sys.PreadOnce(it.Fd, rb); }
            catch (ZErr) { it.Value = null; return; }
            if (B.ParseF64(B.Trim(B.FromBytes(rb, 0, n), " \n")) is not double x)
            {
                it.Value = null;
                return;
            }
            double v = x / KindDiv[(int)it.Kind];
            it.Value = Plausible(it.Kind, v) ? v : null;
        }

        public void Write(Codec.Buf output)
        {
            foreach (var it in Items) WriteRow(output, it.Group, it.LabelStr(), KindUnit[(int)it.Kind], it.Value, it.Max);
        }

        /// Hottest motherboard temperature (t.board), from the last refresh.
        public double? BoardMax()
        {
            double? m = null;
            foreach (var it in Items)
                if (it.Board && it.Value is double v) m = m is double x ? Math.Max(x, v) : v;
            return m;
        }
    }

    /// Linux batteries: the first power_supply of type Battery (uevent).
    public static Battery? LinuxBattery(byte[] buf)
    {
        var ents = Sys.ListDir("/sys/class/power_supply");
        if (ents == null) return null;
        foreach (var name in ents)
        {
            string tp = "/sys/class/power_supply/" + name + "/type";
            if (tp.Length + 1 > 256) continue;
            string? ty = Sys.ReadSmall(tp, 32);
            if (ty == null || ty != "Battery") continue;
            string up = "/sys/class/power_supply/" + name + "/uevent";
            if (up.Length + 1 > 256) continue;
            int fd = Sys.TryOpenRead(up);
            if (fd < 0) continue;
            int n;
            try { n = Sys.PreadAll(fd, buf); }
            catch (ZErr) { continue; }
            finally { Sys.Close(fd); }
            var b = ParseUevent(B.FromBytes(buf, 0, n));
            if (b.Pct != null || b.State.Length > 0) return b;
        }
        return null;
    }

    // ------------------------------------------------------------ macOS SMC keys

    /// Group and descriptive label prefix of an Apple Silicon SMC key. Key
    /// meanings beyond these prefixes are model-specific and undocumented, so
    /// labels keep the raw key ("P-core Tp01").
    public static (string Group, string What)? SmcGroup(string key)
    {
        if (key.Length != 4) return null;
        char k1 = key[1];
        switch (key[0])
        {
            case 'T':
                if (key.Substring(2) == "0P" && k1 == 's') return ("other", "Palm rest");
                return k1 switch
                {
                    'p' => ("cpu", "P-core"),
                    'e' => ("cpu", "E-core"),
                    'C' => ("cpu", "CPU"),
                    'g' or 'G' => ("gpu", "GPU"),
                    'm' => ("memory", "Memory"),
                    's' or 'S' => ("soc", "SoC"),
                    'B' => ("battery", "Battery"),
                    'H' => ("drives", "SSD"),
                    'a' => ("other", "Airflow"),
                    'W' => ("other", "Wi-Fi"),
                    _ => ("other", ""),
                };
            case 'P': return ("power", SmcPowerName(key));
            case 'V': return ("voltage", key == "VD0R" ? "DC in" : "");
            case 'I': return ("current", key == "ID0R" ? "DC in" : "");
            default: return null;
        }
    }

    static string SmcPowerName(string key) => key switch
    {
        "PSTR" => "System total",
        "PDTR" => "DC in",
        "PPBR" => "Battery",
        "PDBR" => "Display",
        "PBwo" => "Display",
        _ => "",
    };
}
