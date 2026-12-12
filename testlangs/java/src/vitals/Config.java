package vitals;

import java.util.ArrayList;
import java.util.List;

/** ~/.config/vitals-java/config.toml, the TOML subset of config.zig. */
public final class Config {
    public static final String IMPL = "vitals-java";

    public record Host(String name, String addr) {}

    public static final class Plug {
        public String kind = "";
        public String url = "";
        public long channel = 0;
        public long interval = 10;
    }

    public String dataDir = "";
    public String socket = "";
    public long interval = Sys.IS_MACOS ? 2 : 1;
    public long fsyncSeconds = 5;
    public Double pricePerKwh = null;
    public String currency = "$";
    public double baselineWatts = 30;
    public double psuEfficiency = 0.9;
    public Store.Tiers tiers = new Store.Tiers();
    public long jobsRetention = 180L * 86400;
    public List<String> listen = new ArrayList<>();
    public List<Host> hosts = new ArrayList<>();
    public Plug plug = new Plug();
    public String agentCoordDir = "";
    public String cgroupRoot = "";
    public boolean jobs = true;
    public boolean mouse = true;
    public String style = "btop";
    public String memGraphs = "merged";
    public String btopTheme = "";
    public long cacheTtl = 900;
    public String procArgs = "local";

    public static String homePath(String rel) {
        String home = Sys.IS_WINDOWS ? Sys.getenv("USERPROFILE") : null;
        if (home == null) home = Sys.getenv("HOME");
        if (home == null) home = Sys.IS_WINDOWS ? System.getProperty("java.io.tmpdir", "C:\\Temp") : "/tmp";
        return home + "/" + rel;
    }

    private static String expand(String p) {
        if (p.startsWith("~/")) return homePath(p.substring(2));
        return p;
    }

    /** Load from `path` or the default location; a missing default file means defaults. */
    public static Config load(String path) {
        Config cfg = new Config();
        String p;
        if (path != null) p = path;
        else if (Sys.IS_WINDOWS) {
            String app = Sys.getenv("APPDATA");
            p = app != null ? app + "/" + IMPL + "/config.toml" : homePath("AppData/Roaming/" + IMPL + "/config.toml");
        } else {
            String x = Sys.getenv("XDG_CONFIG_HOME");
            p = x != null ? x + "/" + IMPL + "/config.toml" : homePath(".config/" + IMPL + "/config.toml");
        }
        if (p.length() >= 1023) throw new VErr("NameTooLong");
        String text;
        try {
            text = Sys.str(Sys.readFile(p, 1 << 20));
        } catch (VErr e) {
            if (e.name.equals("NotFound") && path == null) text = "";
            else throw e;
        }
        cfg.apply(text);
        if (cfg.dataDir.isEmpty()) {
            if (Sys.IS_WINDOWS) {
                String loc = Sys.getenv("LOCALAPPDATA");
                cfg.dataDir = loc != null ? loc + "/" + IMPL : homePath("AppData/Local/" + IMPL);
            } else {
                String x = Sys.getenv("XDG_STATE_HOME");
                cfg.dataDir = x != null ? x + "/" + IMPL : homePath(".local/state/" + IMPL);
            }
        }
        if (cfg.socket.isEmpty()) cfg.socket = defaultSocket(cfg.dataDir);
        if (cfg.agentCoordDir.isEmpty()) cfg.agentCoordDir = homePath(".local/state/agent-coord");
        if (cfg.cgroupRoot.isEmpty()) {
            int uid = Native.getuid();
            cfg.cgroupRoot = "/sys/fs/cgroup/user.slice/user-" + Integer.toUnsignedString(uid) + ".slice/user@" + Integer.toUnsignedString(uid) + ".service";
        }
        cfg.tiers.raw.interval = cfg.interval;
        return cfg;
    }

    public static String defaultSocket(String dataDir) {
        if (Sys.IS_WINDOWS) return WinPipe.defaultName();
        String x = Sys.getenv("XDG_RUNTIME_DIR");
        if (x != null) return x + "/" + IMPL + ".sock";
        return dataDir + "/sock";
    }

    static String unquote(String v) {
        if (v.length() >= 2 && (v.charAt(0) == '"' || v.charAt(0) == '\'') && v.charAt(v.length() - 1) == v.charAt(0))
            return v.substring(1, v.length() - 1);
        return v;
    }

    static String stripComment(String line) {
        char inStr = 0;
        for (int i = 0; i < line.length(); i++) {
            char ch = line.charAt(i);
            if (inStr != 0) {
                if (ch == inStr) inStr = 0;
            } else if (ch == '"' || ch == '\'') {
                inStr = ch;
            } else if (ch == '#') return line.substring(0, i);
        }
        return line;
    }

    static List<String> parseArray(String v) {
        List<String> list = new ArrayList<>();
        String inner = Sys.trim(v, " []");
        for (String item : inner.split(",", -1)) {
            if (item.isEmpty()) continue;
            String t = unquote(Sys.trim(item, " "));
            if (!t.isEmpty()) list.add(t);
        }
        return list;
    }

    static long duration(String v) {
        long d;
        Long n = Sys.parseI64(v);
        if (n != null) {
            try {
                d = Math.multiplyExact(n, 86400L);
            } catch (ArithmeticException e) {
                throw new VErr("BadConfig");
            }
        } else {
            Long x = Sys.parseDuration(v);
            if (x == null) throw new VErr("BadConfig");
            d = x;
        }
        return Sys.clamp(d, 0, Sys.SANE_TIME);
    }

    /** A config number as u32 in [lo, hi] (NaN is lo; huge values saturate). */
    static long toU32(double v, long lo, long hi) {
        if (!(v >= (double) lo)) return lo;
        if (v >= (double) hi) return hi;
        return (long) v;
    }

    private static double num(String v) {
        Double d = Sys.parseFloat(v);
        if (d == null) throw new VErr("BadConfig");
        return d;
    }

    public void apply(String text) {
        String section = "";
        List<Host> hs = new ArrayList<>();
        int lineno = 0;
        for (String raw : text.split("\n", -1)) {
            lineno++;
            String line = Sys.trim(stripComment(raw), " \t\r");
            if (line.isEmpty()) continue;
            if (line.charAt(0) == '[') {
                section = Sys.trim(line, " []");
                continue;
            }
            int eq = line.indexOf('=');
            if (eq < 0) {
                Sys.eprint("vitals: config line " + lineno + ": expected key = value\n");
                throw new VErr("BadConfig");
            }
            String key = unquote(Sys.trim(line.substring(0, eq), " \t"));
            String valRaw = Sys.trim(line.substring(eq + 1), " \t");
            String val = unquote(valRaw);
            if (section.isEmpty() || section.equals("power")) {
                switch (key) {
                    case "data_dir", "dir" -> dataDir = expand(val);
                    case "interval" -> interval = toU32(num(val), 1, 3600);
                    case "fsync_seconds" -> fsyncSeconds = toU32(num(val), 1, 0xffffffffL);
                    case "price_per_kwh" -> pricePerKwh = num(val);
                    case "currency" -> currency = val;
                    case "baseline_watts" -> baselineWatts = num(val);
                    case "psu_efficiency" -> psuEfficiency = num(val);
                    case "agent_coord_dir" -> agentCoordDir = expand(val);
                    case "cgroup_root" -> cgroupRoot = val;
                    case "jobs" -> jobs = !val.equals("false");
                    case "style" -> style = val;
                    case "mouse" -> mouse = !val.equals("false");
                    case "mem_graphs" -> memGraphs = val;
                    case "btop_theme" -> btopTheme = expand(val);
                    default -> { }
                }
            } else if (section.equals("retention")) {
                long d = duration(val);
                switch (key) {
                    case "raw" -> tiers.raw.retention = d;
                    case "1m" -> tiers.m1.retention = d;
                    case "15m" -> tiers.m15.retention = d;
                    case "jobs" -> jobsRetention = d;
                    default -> { }
                }
            } else if (section.equals("cache")) {
                if (key.equals("ttl")) {
                    Long d = Sys.parseDuration(val);
                    if (d == null) throw new VErr("BadConfig");
                    cacheTtl = d;
                }
            } else if (section.equals("api")) {
                switch (key) {
                    case "socket" -> socket = expand(val);
                    case "listen" -> listen = parseArray(valRaw);
                    case "proc_args" -> procArgs = val;
                    default -> { }
                }
            } else if (section.equals("hosts")) {
                hs.add(new Host(key, val));
            } else if (section.equals("plug") || section.equals("power.plug")) {
                switch (key) {
                    case "type" -> plug.kind = val;
                    case "url" -> plug.url = val;
                    case "channel" -> plug.channel = toU32(num(val), 0, 0xffffffffL);
                    case "interval" -> plug.interval = toU32(num(val), 1, 0xffffffffL);
                    default -> { }
                }
            }
        }
        if (!hs.isEmpty()) hosts = hs;
    }
}
