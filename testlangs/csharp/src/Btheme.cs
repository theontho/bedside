// Port of btheme.zig: colours and options for the btop-style view, read from
// the user's btop setup (btop.conf names a theme; theme files hold
// theme[key]="#rrggbb" lines). "Default" is btop's built-in palette.
using System;
using Grad = Vitals.Graph.Grad;
using Ink = Vitals.Term.Ink;

namespace Vitals;

public static unsafe class Btheme
{
    /// A theme (a value type: Zig copies it, `var t = default_theme`).
    public struct Theme
    {
        public Ink MainBg;
        public Ink MainFg;
        public Ink Title;
        public Ink HiFg;
        public Ink InactiveFg;
        public Ink GraphText;
        public Ink MeterBg;
        public Ink DivLine;
        public Ink CpuBox;
        public Ink MemBox;
        public Ink NetBox;
        public Ink ProcBox;
        public Grad Temp;
        public Grad Cpu;
        public Grad Free;
        public Grad Cached;
        public Grad Available;
        public Grad Used;
        public Grad Download;
        public Grad Upload;
        public Grad Process;
    }

    static Ink Hex(uint v) => Ink.Rgb((byte)(v >> 16), (byte)((v >> 8) & 0xff), (byte)(v & 0xff));
    static Grad G3(uint a, uint b, uint c) => new(Hex(a), Hex(b), Hex(c));

    /// btop's built-in "Default" theme.
    public static readonly Theme DefaultTheme = new Theme
    {
        MainBg = Hex(0x000000),
        MainFg = Hex(0xcccccc),
        Title = Hex(0xeeeeee),
        HiFg = Hex(0xb54040),
        InactiveFg = Hex(0x404040),
        GraphText = Hex(0x606060),
        MeterBg = Hex(0x404040),
        DivLine = Hex(0x303030),
        CpuBox = Hex(0x556d59),
        MemBox = Hex(0x6c6c4b),
        NetBox = Hex(0x5c588d),
        ProcBox = Hex(0x805252),
        Temp = G3(0x4897d4, 0x5474e8, 0xff40b6),
        Cpu = G3(0x77ca9b, 0xcbc06c, 0xdc4c4c),
        Free = G3(0x384f21, 0xb5e685, 0xdcff85),
        Cached = G3(0x163350, 0x74e6fc, 0x26c5ff),
        Available = G3(0x4e3f0e, 0xffd77a, 0xffb814),
        Used = G3(0x592b26, 0xd9626d, 0xff4769),
        Download = G3(0x291f75, 0x4f43a3, 0xb0a9de),
        Upload = G3(0x620665, 0x7d4180, 0xdcafde),
        Process = G3(0x80d0a3, 0xdcd179, 0xd45454),
    };

    /// btop.conf options this view follows.
    public struct Opts
    {
        public bool Background = true; // theme_background: paint main_bg
        public bool Rounded = true; // rounded_corners
        public bool SingleGraph = false; // cpu_single_graph: no lower half
        public bool InvertLower = true; // cpu_invert_lower
        public bool Coretemp = true; // show_coretemp
        public bool CpuFreq = true; // show_cpu_freq
        public bool Battery = true; // show_battery
        public bool BatteryWatts = true; // show_battery_watts
        public bool NetSync = true; // net_sync
        public bool SwapDisk = true; // swap_disk
        public bool IoStat = true; // show_io_stat
        public bool Uptime = true; // show_uptime
        public uint UpdateMs = 2000;
        public Opts() { }
    }

    public static Theme Cur = DefaultTheme;
    public static Opts Opts_ = new();
    /// Where the theme came from ("Default", a theme file path).
    public static string Source = "Default";

    /// "#rrggbb", "#gg" (grey) or "r g b" (decimal). Null for anything else,
    /// including "" (unset in the theme).
    public static Ink? ParseColor(string v)
    {
        string t = B.Trim(v, " \t");
        if (t.Length == 7 && t[0] == '#')
        {
            if (B.ParseU(t.Substring(1), 0xFFFFFF, 16) is not ulong x) return null;
            return Ink.Rgb((byte)(x >> 16), (byte)((x >> 8) & 0xff), (byte)(x & 0xff));
        }
        if (t.Length == 3 && t[0] == '#')
        {
            if (B.ParseU(t.Substring(1), 0xFF, 16) is not ulong x) return null;
            return Ink.Rgb((byte)x, (byte)x, (byte)x);
        }
        var toks = B.Tokenize(t, " \t");
        if (toks.Count < 3) return null;
        var c = new byte[3];
        for (int i = 0; i < 3; i++)
        {
            if (B.ParseU8(toks[i]) is not byte b) return null;
            c[i] = b;
        }
        if (toks.Count > 3) return null;
        return Ink.Rgb(c[0], c[1], c[2]);
    }

    static readonly string[] gradNames = { "temp", "cpu", "free", "cached", "available", "used", "download", "upload", "process" };
    static readonly string[] inkNames = { "main_bg", "main_fg", "title", "hi_fg", "inactive_fg", "graph_text", "meter_bg", "div_line", "cpu_box", "mem_box", "net_box", "proc_box" };

    static void SetInk(ref Theme t, int i, Ink c)
    {
        switch (i)
        {
            case 0: t.MainBg = c; break;
            case 1: t.MainFg = c; break;
            case 2: t.Title = c; break;
            case 3: t.HiFg = c; break;
            case 4: t.InactiveFg = c; break;
            case 5: t.GraphText = c; break;
            case 6: t.MeterBg = c; break;
            case 7: t.DivLine = c; break;
            case 8: t.CpuBox = c; break;
            case 9: t.MemBox = c; break;
            case 10: t.NetBox = c; break;
            case 11: t.ProcBox = c; break;
        }
    }

    static void SetGrad(ref Theme t, int i, Grad g)
    {
        switch (i)
        {
            case 0: t.Temp = g; break;
            case 1: t.Cpu = g; break;
            case 2: t.Free = g; break;
            case 3: t.Cached = g; break;
            case 4: t.Available = g; break;
            case 5: t.Used = g; break;
            case 6: t.Download = g; break;
            case 7: t.Upload = g; break;
            case 8: t.Process = g; break;
        }
    }

    /// Apply a theme file over `t`. Gradients follow btop: an unset mid makes
    /// a two-stop gradient, an unset end a flat colour.
    public static void ParseTheme(ref Theme t, string text)
    {
        int ng = gradNames.Length;
        var stops = new Ink?[ng, 3];
        var seen = new bool[ng];
        foreach (string raw in text.Split('\n'))
        {
            string line = B.Trim(raw, " \t\r");
            if (!B.StartsWith(line, "theme[")) continue;
            int close = line.IndexOf(']');
            if (close < 0) continue;
            string key = line.Substring(6, close - 6);
            int eq = line.IndexOf('=', close);
            if (eq < 0) continue;
            string val = B.Trim(line.Substring(eq + 1), " \t\"'");
            Ink? col = ParseColor(val);
            for (int f = 0; f < inkNames.Length; f++)
                if (key == inkNames[f] && col is Ink c) SetInk(ref t, f, c);
            for (int gi = 0; gi < ng; gi++)
            {
                string g = gradNames[gi];
                if (!B.StartsWith(key, g) || key.Length <= g.Length || key[g.Length] != '_') continue;
                string part = key.Substring(g.Length + 1);
                int k;
                if (part == "start") k = 0;
                else if (part == "mid") k = 1;
                else if (part == "end") k = 2;
                else continue;
                stops[gi, k] = col;
                seen[gi] = true;
            }
        }
        for (int gi = 0; gi < ng; gi++)
        {
            if (!seen[gi] || stops[gi, 0] is not Ink s0) continue;
            Ink e = stops[gi, 2] ?? s0;
            Ink m = stops[gi, 1] ?? Ink.Rgb(Avg(s0.R8(), e.R8()), Avg(s0.G8(), e.G8()), Avg(s0.B8(), e.B8()));
            SetGrad(ref t, gi, new Grad(s0, m, e));
        }
    }

    static byte Avg(byte a, byte b) => (byte)((a + b + 1) / 2);

    /// Read btop.conf: returns color_theme and fills the options.
    public static string? ParseConf(ref Opts o, string text)
    {
        string? theme = null;
        foreach (string raw in text.Split('\n'))
        {
            string line = B.Trim(raw, " \t\r");
            if (line.Length == 0 || line[0] == '#') continue;
            int eq = line.IndexOf('=');
            if (eq < 0) continue;
            string key = B.Trim(line.Substring(0, eq), " \t");
            string val = B.Trim(line.Substring(eq + 1), " \t\"");
            bool yes = val == "true" || val == "True";
            switch (key)
            {
                case "color_theme": theme = val; break;
                case "theme_background": o.Background = yes; break;
                case "rounded_corners": o.Rounded = yes; break;
                case "cpu_single_graph": o.SingleGraph = yes; break;
                case "cpu_invert_lower": o.InvertLower = yes; break;
                case "show_coretemp": o.Coretemp = yes; break;
                case "show_cpu_freq": o.CpuFreq = yes; break;
                case "show_battery": o.Battery = yes; break;
                case "show_battery_watts": o.BatteryWatts = yes; break;
                case "net_sync": o.NetSync = yes; break;
                case "swap_disk": o.SwapDisk = yes; break;
                case "show_io_stat": o.IoStat = yes; break;
                case "show_uptime": o.Uptime = yes; break;
                case "update_ms": o.UpdateMs = B.ParseU32(val) ?? o.UpdateMs; break;
            }
        }
        return theme;
    }

    /// Zig readSmall: up to buf.len bytes of the file, null if it cannot be
    /// opened (or the path does not fit the 1024-byte NUL-terminated buffer).
    static string? ReadSmall(int cap, string path)
    {
        if (path.Length + 1 > 1024) return null;
        var pz = new byte[path.Length + 1];
        B.ToBytes(path, pz);
        int fd;
        fixed (byte* p = pz) fd = Libc.open(p, Libc.O_RDONLY, 0);
        if (fd < 0) return null;
        try
        {
            var buf = new byte[cap];
            int n = 0;
            while (n < cap)
            {
                nint r;
                fixed (byte* b = buf) r = Libc.read(fd, b + n, cap - n);
                if (r <= 0) break;
                n += (int)r;
            }
            return B.FromBytes(buf, 0, n);
        }
        finally
        {
            Libc.close(fd);
        }
    }

    static string? ConfigDir()
    {
        string? x = Sys.Getenv("XDG_CONFIG_HOME");
        if (x != null && x.Length > 0)
        {
            string d = x + "/btop";
            return d.Length <= 512 ? d : null;
        }
        string? home = Sys.Getenv("HOME");
        if (home == null) return null;
        string r = home + "/.config/btop";
        return r.Length <= 512 ? r : null;
    }

    static bool EqlIgnoreCase(string a, string b)
    {
        if (a.Length != b.Length) return false;
        for (int i = 0; i < a.Length; i++)
        {
            char x = a[i], y = b[i];
            if (x >= 'A' && x <= 'Z') x = (char)(x + 32);
            if (y >= 'A' && y <= 'Z') y = (char)(y + 32);
            if (x != y) return false;
        }
        return true;
    }

    /// Load options from btop.conf and the theme it names; `override` (vitals
    /// config `btop_theme`) is a theme name or path that wins over btop.conf.
    public static void Load(string override_)
    {
        Cur = DefaultTheme;
        Opts_ = new Opts();
        Source = "Default";
        string dir = ConfigDir() ?? "";
        string name = "Default";
        if (dir.Length > 0)
        {
            string p = dir + "/btop.conf";
            if (p.Length > 600) p = "";
            if (ReadSmall(64 * 1024, p) is string text && ParseConf(ref Opts_, text) is string n)
                name = n.Length > 512 ? n.Substring(0, 512) : n;
        }
        if (override_.Length > 0) name = override_;
        if (name.Length == 0 || EqlIgnoreCase(name, "Default") || EqlIgnoreCase(name, "TTY")) return;
        string? body = null;
        if (name.IndexOf('/') >= 0)
        {
            body = ReadSmall(64 * 1024, name);
            if (body == null) return;
            Source = name.Length <= 512 ? name : "";
        }
        else
        {
            string[] dirs = { dir, "/usr/share/btop", "/usr/local/share/btop", "/opt/homebrew/share/btop" };
            foreach (string d in dirs)
            {
                if (d.Length == 0) continue;
                string p = d + "/themes/" + name + ".theme";
                if (p.Length > 600) continue;
                if (ReadSmall(64 * 1024, p) is string t)
                {
                    Source = p.Length <= 512 ? p : "";
                    body = t;
                    break;
                }
            }
            if (body == null) return;
        }
        ParseTheme(ref Cur, body);
    }
}
