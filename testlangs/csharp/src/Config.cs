// config.zig: ~/.config/vitals-cs/config.toml, a small TOML subset.
// `[section]`, `key = value` with numbers, "strings", true/false and
// ["string", ...] arrays, # comments.
using System;
using System.Collections.Generic;

namespace Vitals;

public sealed class Config
{
    public const string Impl = "vitals-cs";

    public sealed class Host
    {
        public string Name;
        public string Addr;
        public Host(string name, string addr) { Name = name; Addr = addr; }
    }

    public sealed class PlugConf
    {
        public string Kind = "";
        public string Url = "";
        public uint Channel = 0;
        public uint Interval = 10;
    }

    public string DataDir = "";
    public string Socket = "";
    public uint Interval = Sys.IsMacos ? 2u : 1u;
    public uint FsyncSeconds = 5;
    public double? PricePerKwh = null;
    public string Currency = "$";
    public double BaselineWatts = 30;
    public double PsuEfficiency = 0.9;
    public Store.Tiers Tiers = new();
    public long JobsRetention = 180 * 86400;
    public string[] Listen = Array.Empty<string>();
    public Host[] Hosts = Array.Empty<Host>();
    public PlugConf Plug = new();
    public string AgentCoordDir = "";
    public string CgroupRoot = "";
    public bool Jobs = true;
    /// TUI: mouse reporting (clicks, wheel, swipes).
    public bool Mouse = true;
    /// TUI look: "classic" or "btop".
    public string Style = "btop";
    /// btop view memory box: "merged" or "split"
    public string MemGraphs = "merged";
    /// btop view theme: a btop theme name or path ("" = what btop.conf says)
    public string BtopTheme = "";
    /// TUI: how long a host switched away from keeps its state ([cache] ttl)
    public long CacheTtl = 900;
    /// [api] proc_args: "local", "all" or "none"
    public string ProcArgs = "local";

    public static string HomePath(string rel)
    {
        if (Sys.IsWindows)
        {
            string home = Sys.Getenv("USERPROFILE") ?? Sys.Getenv("HOME") ?? B.FromUtf16(System.IO.Path.GetTempPath().TrimEnd('\\', '/'));
            return home + "/" + rel;
        }
        string h = Sys.Getenv("HOME") ?? "/tmp";
        return h + "/" + rel;
    }

    static string Expand(string p) => p.StartsWith("~/", StringComparison.Ordinal) ? HomePath(p.Substring(2)) : p;

    /// Load config from `path` (or the default location); missing file = defaults.
    public static Config Load(string? path)
    {
        var cfg = new Config();
        string p;
        if (path != null) p = path;
        else if (Sys.Getenv("XDG_CONFIG_HOME") is string x) p = x + "/" + Impl + "/config.toml";
        else if (Sys.IsWindows && Sys.Getenv("LOCALAPPDATA") is string la) p = la + "/" + Impl + "/config.toml";
        else p = HomePath(".config/" + Impl + "/config.toml");
        if (p.Length + 1 > 1024) throw new ZErr("NameTooLong");
        string text;
        try { text = Sys.ReadFileAlloc(p, 1 << 20); }
        catch (ZErr e) when (e.Name == "NotFound" && path == null) { text = ""; }
        Apply(cfg, text);
        if (cfg.DataDir.Length == 0)
        {
            if (Sys.Getenv("XDG_STATE_HOME") is string s) cfg.DataDir = s + "/" + Impl;
            else if (Sys.IsWindows && Sys.Getenv("LOCALAPPDATA") is string la2) cfg.DataDir = la2 + "/" + Impl;
            else cfg.DataDir = HomePath(".local/state/" + Impl);
        }
        if (cfg.Socket.Length == 0) cfg.Socket = DefaultSocket(cfg.DataDir);
        if (cfg.AgentCoordDir.Length == 0) cfg.AgentCoordDir = HomePath(".local/state/agent-coord");
        if (cfg.CgroupRoot.Length == 0 && !Sys.IsWindows)
        {
            uint uid = Libc.getuid();
            cfg.CgroupRoot = $"/sys/fs/cgroup/user.slice/user-{uid}.slice/user@{uid}.service";
        }
        cfg.Tiers.Raw.Interval = cfg.Interval;
        return cfg;
    }

    public static string DefaultSocket(string dataDir)
    {
        if (Sys.IsWindows) return WinPipe.DefaultPipeName();
        if (Sys.Getenv("XDG_RUNTIME_DIR") is string x) return x + "/" + Impl + ".sock";
        return dataDir + "/sock";
    }

    static string Unquote(string v)
    {
        if (v.Length >= 2 && (v[0] == '"' || v[0] == '\'') && v[v.Length - 1] == v[0]) return v.Substring(1, v.Length - 2);
        return v;
    }

    static string StripComment(string line)
    {
        char inStr = '\0';
        for (int i = 0; i < line.Length; i++)
        {
            char ch = line[i];
            if (inStr != '\0')
            {
                if (ch == inStr) inStr = '\0';
            }
            else if (ch == '"' || ch == '\'') inStr = ch;
            else if (ch == '#') return line.Substring(0, i);
        }
        return line;
    }

    static string[] ParseArray(string v)
    {
        var list = new List<string>();
        string inner = B.Trim(v, " []");
        foreach (var item in B.Tokenize(inner, ","))
        {
            string t = Unquote(B.Trim(item, " "));
            if (t.Length > 0) list.Add(t);
        }
        return list.ToArray();
    }

    static long Duration(string v)
    {
        long d;
        if (B.ParseI64(v) is long n)
        {
            try { d = checked(n * 86400); } catch (OverflowException) { throw new ZErr("BadConfig"); }
        }
        else d = Sys.ParseDuration(v) ?? throw new ZErr("BadConfig");
        return Math.Clamp(d, 0, Sys.SaneTimeLimit);
    }

    /// A config number as u32 in [lo, hi]: NaN is lo, huge values saturate.
    static uint ToU32(double v, uint lo, uint hi)
    {
        if (!(v >= lo)) return lo;
        if (v >= hi) return hi;
        return (uint)v;
    }

    static double Num(string v) => B.ParseF64(v) ?? throw new ZErr("BadConfig");

    public static void Apply(Config cfg, string text)
    {
        string section = "";
        var hosts = new List<Host>();
        int lineno = 0;
        foreach (var raw in text.Split('\n'))
        {
            lineno++;
            string line = B.Trim(StripComment(raw), " \t\r");
            if (line.Length == 0) continue;
            if (line[0] == '[')
            {
                section = B.Trim(line, " []");
                continue;
            }
            int eq = line.IndexOf('=');
            if (eq < 0)
            {
                Sys.Eprint($"vitals: config line {lineno}: expected key = value\n");
                throw new ZErr("BadConfig");
            }
            string key = Unquote(B.Trim(line.Substring(0, eq), " \t"));
            string valRaw = B.Trim(line.Substring(eq + 1), " \t");
            string val = Unquote(valRaw);
            if (section.Length == 0 || section == "power")
            {
                switch (key)
                {
                    case "data_dir": case "dir": cfg.DataDir = Expand(val); break;
                    case "interval": cfg.Interval = ToU32(Num(val), 1, 3600); break;
                    case "fsync_seconds": cfg.FsyncSeconds = ToU32(Num(val), 1, uint.MaxValue); break;
                    case "price_per_kwh": cfg.PricePerKwh = Num(val); break;
                    case "currency": cfg.Currency = val; break;
                    case "baseline_watts": cfg.BaselineWatts = Num(val); break;
                    case "psu_efficiency": cfg.PsuEfficiency = Num(val); break;
                    case "agent_coord_dir": cfg.AgentCoordDir = Expand(val); break;
                    case "cgroup_root": cfg.CgroupRoot = val; break;
                    case "jobs": cfg.Jobs = val != "false"; break;
                    case "style": cfg.Style = val; break;
                    case "mouse": cfg.Mouse = val != "false"; break;
                    case "mem_graphs": cfg.MemGraphs = val; break;
                    case "btop_theme": cfg.BtopTheme = Expand(val); break;
                }
            }
            else if (section == "retention")
            {
                long d = Duration(val);
                switch (key)
                {
                    case "raw": cfg.Tiers.Raw.Retention = d; break;
                    case "1m": cfg.Tiers.M1.Retention = d; break;
                    case "15m": cfg.Tiers.M15.Retention = d; break;
                    case "jobs": cfg.JobsRetention = d; break;
                }
            }
            else if (section == "cache")
            {
                if (key == "ttl") cfg.CacheTtl = Sys.ParseDuration(val) ?? throw new ZErr("BadConfig");
            }
            else if (section == "api")
            {
                if (key == "socket") cfg.Socket = Expand(val);
                else if (key == "listen") cfg.Listen = ParseArray(valRaw);
                else if (key == "proc_args") cfg.ProcArgs = val;
            }
            else if (section == "hosts")
            {
                hosts.Add(new Host(key, val));
            }
            else if (section == "plug" || section == "power.plug")
            {
                switch (key)
                {
                    case "type": cfg.Plug.Kind = val; break;
                    case "url": cfg.Plug.Url = val; break;
                    case "channel": cfg.Plug.Channel = ToU32(Num(val), 0, uint.MaxValue); break;
                    case "interval": cfg.Plug.Interval = ToU32(Num(val), 1, uint.MaxValue); break;
                }
            }
        }
        if (hosts.Count > 0) cfg.Hosts = hosts.ToArray();
    }
}
