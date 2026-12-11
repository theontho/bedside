package vitals;

import vitals.Graph.Grad;

/** Colours and options for the btop-style view, read from btop's setup (btheme.zig). */
public final class BTheme {
    private BTheme() {}

    public static final class Theme implements Cloneable {
        public int mainBg, mainFg, title, hiFg, inactiveFg, graphText, meterBg, divLine, cpuBox, memBox, netBox, procBox;
        public Grad temp, cpu, free, cached, available, used, download, upload, process;

        public Theme copy() {
            try {
                return (Theme) clone();
            } catch (CloneNotSupportedException e) {
                throw new AssertionError(e);
            }
        }
    }

    static int hex(String s) {
        int v = Integer.parseInt(s, 16);
        return Term.rgb(v >> 16, (v >> 8) & 0xff, v & 0xff);
    }

    static Grad g3(String a, String b, String c) {
        return new Grad(hex(a), hex(b), hex(c));
    }

    public static Theme defaultTheme() {
        Theme t = new Theme();
        t.mainBg = hex("000000");
        t.mainFg = hex("cccccc");
        t.title = hex("eeeeee");
        t.hiFg = hex("b54040");
        t.inactiveFg = hex("404040");
        t.graphText = hex("606060");
        t.meterBg = hex("404040");
        t.divLine = hex("303030");
        t.cpuBox = hex("556d59");
        t.memBox = hex("6c6c4b");
        t.netBox = hex("5c588d");
        t.procBox = hex("805252");
        t.temp = g3("4897d4", "5474e8", "ff40b6");
        t.cpu = g3("77ca9b", "cbc06c", "dc4c4c");
        t.free = g3("384f21", "b5e685", "dcff85");
        t.cached = g3("163350", "74e6fc", "26c5ff");
        t.available = g3("4e3f0e", "ffd77a", "ffb814");
        t.used = g3("592b26", "d9626d", "ff4769");
        t.download = g3("291f75", "4f43a3", "b0a9de");
        t.upload = g3("620665", "7d4180", "dcafde");
        t.process = g3("80d0a3", "dcd179", "d45454");
        return t;
    }

    public static final Theme DEFAULT = defaultTheme();

    public static final class Opts {
        public boolean background = true, rounded = true, singleGraph = false, invertLower = true, coretemp = true,
                cpuFreq = true, battery = true, batteryWatts = true, netSync = true, swapDisk = true, ioStat = true,
                uptime = true;
        public long updateMs = 2000;
    }

    public static Theme cur = defaultTheme();
    public static Opts opts = new Opts();
    public static String source = "Default";

    /** Parse an unsigned hex/decimal integer of at most `bits` bits (std.fmt.parseInt); -1 on error. */
    static long parseUint(String s, int radix, int bits) {
        if (s.isEmpty()) return -1;
        int i = 0;
        if (s.charAt(0) == '+') i = 1;
        if (i == s.length()) return -1;
        long v = 0;
        boolean any = false;
        for (; i < s.length(); i++) {
            char c = s.charAt(i);
            if (c == '_') {
                // Zig allows underscores between digits
                if (!any || i + 1 == s.length() || s.charAt(i + 1) == '_') return -1;
                continue;
            }
            int d = Character.digit(c, radix);
            if (c > 0x7f || d < 0) return -1;
            v = v * radix + d;
            any = true;
            if (v >= (1L << bits)) return -1;
        }
        return any ? v : -1;
    }

    /** "#rrggbb", "#gg" or "r g b"; -1 (null) for anything else. */
    public static int parseColor(String v) {
        String t = Sys.trim(v, " \t");
        if (t.length() == 7 && t.charAt(0) == '#') {
            long x = parseUint(t.substring(1), 16, 24);
            if (x < 0) return -1;
            return Term.rgb((int) (x >> 16), (int) ((x >> 8) & 0xff), (int) (x & 0xff));
        }
        if (t.length() == 3 && t.charAt(0) == '#') {
            long x = parseUint(t.substring(1), 16, 8);
            if (x < 0) return -1;
            return Term.rgb((int) x, (int) x, (int) x);
        }
        String[] toks = tokenize(t);
        if (toks.length < 3) return -1;
        int[] c = new int[3];
        for (int i = 0; i < 3; i++) {
            long x = parseUint(toks[i], 10, 8);
            if (x < 0) return -1;
            c[i] = (int) x;
        }
        if (toks.length > 3) return -1;
        return Term.rgb(c[0], c[1], c[2]);
    }

    static String[] tokenize(String t) {
        java.util.ArrayList<String> out = new java.util.ArrayList<>();
        int i = 0;
        while (i < t.length()) {
            while (i < t.length() && (t.charAt(i) == ' ' || t.charAt(i) == '\t')) i++;
            int a = i;
            while (i < t.length() && t.charAt(i) != ' ' && t.charAt(i) != '\t') i++;
            if (i > a) out.add(t.substring(a, i));
        }
        return out.toArray(new String[0]);
    }

    static final String[] GRADS = {"temp", "cpu", "free", "cached", "available", "used", "download", "upload", "process"};

    static void setField(Theme t, String f, int c) {
        switch (f) {
            case "main_bg" -> t.mainBg = c;
            case "main_fg" -> t.mainFg = c;
            case "title" -> t.title = c;
            case "hi_fg" -> t.hiFg = c;
            case "inactive_fg" -> t.inactiveFg = c;
            case "graph_text" -> t.graphText = c;
            case "meter_bg" -> t.meterBg = c;
            case "div_line" -> t.divLine = c;
            case "cpu_box" -> t.cpuBox = c;
            case "mem_box" -> t.memBox = c;
            case "net_box" -> t.netBox = c;
            case "proc_box" -> t.procBox = c;
            default -> {}
        }
    }

    static void setGrad(Theme t, int gi, Grad g) {
        switch (gi) {
            case 0 -> t.temp = g;
            case 1 -> t.cpu = g;
            case 2 -> t.free = g;
            case 3 -> t.cached = g;
            case 4 -> t.available = g;
            case 5 -> t.used = g;
            case 6 -> t.download = g;
            case 7 -> t.upload = g;
            default -> t.process = g;
        }
    }

    /** Apply a theme file over t. */
    public static void parseTheme(Theme t, String text) {
        int[][] stops = new int[GRADS.length][3];
        for (int[] s : stops) java.util.Arrays.fill(s, -1);
        boolean[] seen = new boolean[GRADS.length];
        for (String raw : text.split("\n", -1)) {
            String line = Sys.trim(raw, " \t\r");
            if (!line.startsWith("theme[")) continue;
            int close = line.indexOf(']');
            if (close < 0) continue;
            if (close < 6) continue; // Zig would panic on line[6..close]; "theme[" contains no ']'
            String key = line.substring(6, close);
            int eq = line.indexOf('=', close);
            if (eq < 0) continue;
            String val = Sys.trim(line.substring(eq + 1), " \t\"'");
            int col = parseColor(val);
            if (col != -1) setField(t, key, col);
            for (int gi = 0; gi < GRADS.length; gi++) {
                String g = GRADS[gi];
                if (!key.startsWith(g) || key.length() <= g.length() || key.charAt(g.length()) != '_') continue;
                String part = key.substring(g.length() + 1);
                int k;
                if (part.equals("start")) k = 0;
                else if (part.equals("mid")) k = 1;
                else if (part.equals("end")) k = 2;
                else continue;
                stops[gi][k] = col;
                seen[gi] = true;
            }
        }
        for (int gi = 0; gi < GRADS.length; gi++) {
            if (seen[gi] && stops[gi][0] != -1) {
                int s0 = stops[gi][0];
                int e = stops[gi][2] != -1 ? stops[gi][2] : s0;
                int m = stops[gi][1] != -1 ? stops[gi][1]
                        : Term.rgb(avg(Term.r8(s0), Term.r8(e)), avg(Term.g8(s0), Term.g8(e)), avg(Term.b8(s0), Term.b8(e)));
                setGrad(t, gi, new Grad(s0, m, e));
            }
        }
    }

    static int avg(int a, int b) {
        return (a + b + 1) / 2;
    }

    /** Read btop.conf: returns color_theme (or null) and fills the options. */
    public static String parseConf(Opts o, String text) {
        String theme = null;
        for (String raw : text.split("\n", -1)) {
            String line = Sys.trim(raw, " \t\r");
            if (line.isEmpty() || line.charAt(0) == '#') continue;
            int eq = line.indexOf('=');
            if (eq < 0) continue;
            String key = Sys.trim(line.substring(0, eq), " \t");
            String val = Sys.trim(line.substring(eq + 1), " \t\"");
            boolean yes = val.equals("true") || val.equals("True");
            switch (key) {
                case "color_theme" -> theme = val;
                case "theme_background" -> o.background = yes;
                case "rounded_corners" -> o.rounded = yes;
                case "cpu_single_graph" -> o.singleGraph = yes;
                case "cpu_invert_lower" -> o.invertLower = yes;
                case "show_coretemp" -> o.coretemp = yes;
                case "show_cpu_freq" -> o.cpuFreq = yes;
                case "show_battery" -> o.battery = yes;
                case "show_battery_watts" -> o.batteryWatts = yes;
                case "net_sync" -> o.netSync = yes;
                case "swap_disk" -> o.swapDisk = yes;
                case "show_io_stat" -> o.ioStat = yes;
                case "show_uptime" -> o.uptime = yes;
                case "update_ms" -> {
                    long v = parseUint(val, 10, 32);
                    if (v >= 0) o.updateMs = v;
                }
                default -> {}
            }
        }
        return theme;
    }

    static String readSmall(String path, int cap) {
        if (path.length() >= 1024) return null;
        try (java.io.FileInputStream in = new java.io.FileInputStream(Sys.utf8(path))) {
            byte[] b = in.readNBytes(cap);
            return Sys.str(b);
        } catch (java.io.IOException | RuntimeException e) {
            return null;
        }
    }

    static String configDir() {
        String x = Sys.getenv("XDG_CONFIG_HOME");
        if (x != null && !x.isEmpty()) {
            String r = x + "/btop";
            return r.length() <= 512 ? r : null;
        }
        String home = Sys.getenv("HOME");
        if (home == null) return null;
        String r = home + "/.config/btop";
        return r.length() <= 512 ? r : null;
    }

    /** Load options from btop.conf and the theme it names; override wins. */
    public static void load(String override) {
        cur = defaultTheme();
        opts = new Opts();
        source = "Default";
        String dir = configDir();
        if (dir == null) dir = "";
        String name = "Default";
        if (!dir.isEmpty()) {
            String p = dir + "/btop.conf";
            if (p.length() > 600) p = "";
            String text = readSmall(p, 64 * 1024);
            if (text != null) {
                String n = parseConf(opts, text);
                if (n != null) name = n.length() > 512 ? n.substring(0, 512) : n;
            }
        }
        if (!override.isEmpty()) name = override;
        if (name.isEmpty() || name.equalsIgnoreCase("Default") || name.equalsIgnoreCase("TTY")) return;
        String text = null;
        if (name.indexOf('/') >= 0) {
            text = readSmall(name, 64 * 1024);
            if (text == null) return;
            source = name.length() <= 512 ? name : "";
        } else {
            String[] dirs = {dir, "/usr/share/btop", "/usr/local/share/btop", "/opt/homebrew/share/btop"};
            for (String d : dirs) {
                if (d.isEmpty()) continue;
                String p = d + "/themes/" + name + ".theme";
                if (p.length() > 600) continue;
                text = readSmall(p, 64 * 1024);
                if (text != null) {
                    source = p;
                    break;
                }
            }
            if (text == null) return;
        }
        parseTheme(cur, text);
    }
}
