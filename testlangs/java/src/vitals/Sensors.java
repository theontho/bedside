package vitals;

import java.util.ArrayList;
import java.util.List;

/**
 * Port of sensors.zig: the sensors panel's list (every temperature, fan,
 * voltage, current and power reading), the 'N' text format, battery details
 * and the Linux hwmon scanner. Optional numbers are NaN when absent (Zig null).
 */
public final class Sensors {
    private Sensors() {}

    /** Group order for display. Unknown groups sort last. */
    public static final String[] GROUPS = {"cpu", "gpu", "soc", "memory", "drives", "battery", "fans", "board", "power", "other", "voltage", "current"};

    public static int groupRank(String g) {
        for (int i = 0; i < GROUPS.length; i++) if (GROUPS[i].equals(g)) return i;
        return GROUPS.length;
    }

    /** One row of an 'N' answer. value/max NaN when absent; text for non-numeric values. */
    public static final class Entry {
        public String group = "";
        public String label = "";
        /** C rpm V A W % mAh min cycles, or "" (count or text) */
        public String unit = "";
        public double value = Double.NaN;
        /** upper bound for a meter: fan max rpm, critical temperature, design capacity */
        public double max = Double.NaN;
        public String text = "";
    }

    private static void field(Codec.Buf out, String s) {
        for (int i = 0; i < s.length(); i++) {
            char ch = s.charAt(i);
            out.byte_(ch == '\t' || ch == '\n' || ch == '\r' ? ' ' : ch);
        }
    }

    private static String fmtVal(String unit, double v) {
        String s;
        if (unit.equals("V") || unit.equals("A")) s = ZigFmt.fmt(v, 3);
        else if (unit.equals("W") || unit.equals("C")) s = ZigFmt.fmt(v, 2);
        else s = ZigFmt.fmt(v, 0);
        // Zig formats into a 48-byte buffer: "-" when it does not fit
        return s.length() > 48 ? "-" : s;
    }

    /** group TAB label TAB unit TAB value [TAB max]; nothing when value is NaN or infinite. */
    public static void writeRow(Codec.Buf out, String group, String label, String unit, double value, double max) {
        if (Double.isNaN(value) || Double.isInfinite(value)) return;
        field(out, group);
        out.byte_('\t');
        field(out, label);
        out.byte_('\t');
        field(out, unit);
        out.byte_('\t');
        out.str8(fmtVal(unit, value));
        if (!Double.isNaN(max) && !Double.isInfinite(max) && max > 0) {
            out.byte_('\t');
            out.str8(fmtVal(unit, max));
        }
        out.byte_('\n');
    }

    /** A text value (unit empty): "battery TAB State TAB TAB charging". */
    public static void writeText(Codec.Buf out, String group, String label, String text) {
        field(out, group);
        out.byte_('\t');
        field(out, label);
        out.str8("\t\t");
        field(out, text);
        out.byte_('\n');
    }

    /** Parse an 'N' payload: key=value header lines up to an empty line, then rows. */
    public static List<Entry> parse(String text, int maxRows) {
        List<Entry> rows = new ArrayList<>();
        Parse.Split it = new Parse.Split(text, '\n');
        String line;
        while ((line = it.next()) != null) if (line.isEmpty()) break;
        while ((line = it.next()) != null) {
            if (rows.size() == maxRows) break;
            if (line.isEmpty()) continue;
            Parse.Split f = new Parse.Split(line, '\t');
            String g = f.next(), l = f.next(), u = f.next();
            if (g == null || l == null || u == null) continue;
            String v = f.next();
            if (v == null) continue;
            Entry e = new Entry();
            e.group = g;
            e.label = l;
            e.unit = u;
            Double x = Sys.parseFloat(v);
            e.value = (x != null && !x.isNaN() && !x.isInfinite()) ? x : Double.NaN;
            if (Double.isNaN(e.value)) e.text = v;
            String m = f.next();
            if (m != null) {
                Double mx = Sys.parseFloat(m);
                e.max = mx == null ? Double.NaN : mx;
            }
            rows.add(e);
        }
        return rows;
    }

    // ---------------------------------------------------------------- battery

    /** Battery details (macOS AppleSmartBattery, Linux power_supply); NaN = absent. */
    public static final class Battery {
        public double pct = Double.NaN;
        /** charging, discharging, full, not charging, on AC */
        public String state = "";
        public double cycles = Double.NaN;
        public double designCycles = Double.NaN;
        /** % of design capacity */
        public double health = Double.NaN;
        public double fullMah = Double.NaN;
        public double designMah = Double.NaN;
        public double fullWh = Double.NaN;
        public double designWh = Double.NaN;
        /** + charging, - discharging */
        public double watts = Double.NaN;
        public double volts = Double.NaN;
        public double amps = Double.NaN;
        public double temp = Double.NaN;
        /** to empty (discharging) or to full (charging) */
        public double minutes = Double.NaN;
        public double adapterW = Double.NaN;

        public void write(Codec.Buf out) {
            String g = "battery";
            writeRow(out, g, "Charge", "%", pct, 100);
            if (!state.isEmpty()) writeText(out, g, "State", state);
            writeRow(out, g, "Health", "%", health, 100);
            writeRow(out, g, "Cycles", "cycles", cycles, designCycles);
            writeRow(out, g, "Full charge", "mAh", fullMah, designMah);
            writeRow(out, g, "Full charge", "Wh", fullWh, designWh);
            writeRow(out, g, "Power", "W", watts, Double.NaN);
            writeRow(out, g, "Voltage", "V", volts, Double.NaN);
            writeRow(out, g, "Current", "A", amps, Double.NaN);
            writeRow(out, g, "Temperature", "C", temp, Double.NaN);
            writeRow(out, g, !Double.isNaN(watts) && watts > 0 ? "Time to full" : "Time left", "min", minutes, Double.NaN);
            writeRow(out, g, "Adapter", "W", adapterW, Double.NaN);
        }
    }

    private static double nz(Double x, double div) {
        return x == null ? Double.NaN : x / div;
    }

    /** Linux /sys/class/power_supply/<BAT>/uevent (POWER_SUPPLY_* lines). */
    public static Battery parseUevent(String text) {
        Battery b = new Battery();
        String st = "";
        double enNow = Double.NaN, chNow = Double.NaN, cur = Double.NaN, pw = Double.NaN;
        boolean hasEn = false, hasCh = false, hasCur = false, hasPw = false;
        Parse.Split it = new Parse.Split(text, '\n');
        String line;
        while ((line = it.next()) != null) {
            int eq = line.indexOf('=');
            if (eq < 0) continue;
            if (!line.startsWith("POWER_SUPPLY_")) continue;
            if (eq < 13) continue; // Zig would panic on a slice start past its end
            String k = line.substring(13, eq);
            String v = line.substring(eq + 1);
            Double x = Sys.parseFloat(v);
            switch (k) {
                case "STATUS" -> st = v;
                case "CAPACITY" -> b.pct = nz(x, 1);
                case "CYCLE_COUNT" -> b.cycles = nz(x, 1);
                case "ENERGY_FULL" -> b.fullWh = nz(x, 1e6);
                case "ENERGY_FULL_DESIGN" -> b.designWh = nz(x, 1e6);
                case "ENERGY_NOW" -> { enNow = nz(x, 1e6); hasEn = x != null; }
                case "CHARGE_FULL" -> b.fullMah = nz(x, 1e3);
                case "CHARGE_FULL_DESIGN" -> b.designMah = nz(x, 1e3);
                case "CHARGE_NOW" -> { chNow = nz(x, 1e3); hasCh = x != null; }
                case "POWER_NOW" -> { pw = nz(x, 1e6); hasPw = x != null; }
                case "CURRENT_NOW" -> { cur = nz(x, 1e6); hasCur = x != null; }
                case "VOLTAGE_NOW" -> b.volts = nz(x, 1e6);
                case "TEMP" -> b.temp = nz(x, 10);
                default -> {}
            }
        }
        b.state = switch (st) {
            case "Charging" -> "charging";
            case "Discharging" -> "discharging";
            case "Full" -> "full";
            case "Not charging" -> "not charging";
            default -> "";
        };
        double sign = b.state.equals("discharging") ? -1 : 1;
        boolean hasVolts = !Double.isNaN(b.volts);
        if (!hasPw && hasCur && hasVolts) {
            pw = cur * b.volts;
            hasPw = true;
        }
        if (hasPw) b.watts = sign * Math.abs(pw);
        if (hasCur) b.amps = sign * Math.abs(cur);
        if (!Double.isNaN(b.fullWh) && !Double.isNaN(b.designWh) && b.designWh > 0) b.health = 100 * b.fullWh / b.designWh;
        else if (!Double.isNaN(b.fullMah) && !Double.isNaN(b.designMah) && b.designMah > 0) b.health = 100 * b.fullMah / b.designMah;
        if (hasPw) {
            double w = b.watts;
            if (Math.abs(w) > 0.05) {
                if (hasEn) {
                    double full = Double.isNaN(b.fullWh) ? enNow : b.fullWh;
                    b.minutes = 60 * (w < 0 ? enNow : zmax(full - enNow, 0)) / Math.abs(w);
                } else if (hasCh && hasCur) {
                    double a = b.amps;
                    if (Math.abs(a) > 0.001) {
                        double full = Double.isNaN(b.fullMah) ? chNow : b.fullMah;
                        b.minutes = 60 * (a < 0 ? chNow : zmax(full - chNow, 0)) / 1000 / Math.abs(a);
                    }
                }
            }
        }
        if (b.state.isEmpty() && Double.isNaN(b.pct)) return new Battery();
        return b;
    }

    /** Zig @max on floats (NaN loses to a number). */
    static double zmax(double a, double b) {
        if (Double.isNaN(a)) return b;
        if (Double.isNaN(b)) return a;
        return Math.max(a, b);
    }

    // ---------------------------------------------------------------- Linux hwmon

    /** Group of an hwmon chip by its driver name. */
    public static String chipGroup(String name) {
        if (name.equals("k10temp") || name.equals("zenpower") || name.equals("coretemp") || name.equals("cpu_thermal") || name.startsWith("x86_pkg")) return "cpu";
        if (name.equals("amdgpu") || name.equals("radeon") || name.equals("nouveau") || name.equals("i915") || name.equals("xe")) return "gpu";
        if (name.equals("nvme") || name.equals("drivetemp")) return "drives";
        if (name.equals("spd5118") || name.equals("jc42")) return "memory";
        if (name.startsWith("BAT") || name.equals("battery")) return "battery";
        if (name.startsWith("nct") || name.startsWith("it8") || name.startsWith("w83") || name.startsWith("f71") || name.startsWith("asus")
                || name.equals("gigabyte_wmi") || name.equals("dell_smm") || name.equals("thinkpad") || name.startsWith("applesmc")) return "board";
        return "other";
    }

    /** Motherboard (Super I/O, WMI, EC) temperatures make up t.board. */
    public static boolean isBoardChip(String name) {
        return chipGroup(name).equals("board");
    }

    public static final int TEMP = 0, FAN = 1, IN = 2, CURR = 3, POWER = 4;
    static final String[] KIND_PREFIX = {"temp", "fan", "in", "curr", "power"};
    static final String[] KIND_UNIT = {"C", "rpm", "V", "A", "W"};
    static final double[] KIND_DIV = {1000, 1, 1000, 1000, 1e6};

    /** "temp3_input" -> {kind, n}; also power1_average. Null otherwise. */
    public static long[] hwmonFile(String name) {
        int us = name.indexOf('_');
        if (us < 0) return null;
        String suffix = name.substring(us + 1);
        if (!suffix.equals("input") && !suffix.equals("average")) return null;
        for (int k = 0; k < KIND_PREFIX.length; k++) {
            String p = KIND_PREFIX[k];
            if (!name.startsWith(p)) continue;
            if (p.length() > us) continue; // Zig: name[p.len..us] with p.len > us would panic; prefixes never pass '_'
            String digits = name.substring(p.length(), us);
            if (digits.isEmpty()) continue;
            Long n = Sys.parseInt(digits, 0, 0xffffffffL);
            if (n == null) continue;
            if (!suffix.equals("input") && k != POWER) return null;
            return new long[] {k, n};
        }
        return null;
    }

    /** A plausible reading (absent sensors report 0, -273 or huge values). */
    public static boolean plausible(int kind, double v) {
        return switch (kind) {
            case TEMP -> v > -40 && v < 200 && v != 0;
            case FAN -> v >= 0 && v < 30000;
            case IN -> v > -100 && v < 1000;
            case CURR -> v > -1000 && v < 1000;
            default -> v >= 0 && v < 5000;
        };
    }

    public static final class Item {
        public int fd;
        public int kind;
        public String group;
        public String label = "";
        public double max = Double.NaN;
        /** nvme / drivetemp: device commands, every 10 s */
        public boolean slow;
        public boolean board;
        /** read periodically by the collector (t.board, fan.N) */
        public boolean stored;
        public double value = Double.NaN;
        public boolean hasValue;

        public String labelStr() { return label; }
    }

    /**
     * Every hwmon reading (Linux), re-scanned every 60 s, read on demand at
     * most every 2 s (drive sensors every 10 s).
     */
    public static final class Hwmon {
        public String root = "/sys/class/hwmon";
        public final List<Item> items = new ArrayList<>();
        public long scanNs = 0, readNs = 0, slowNs = 0;

        public void deinit() { closeAll(); }

        private void closeAll() {
            for (Item it : items) Parse.close(it.fd);
            items.clear();
        }

        private static int cmpName(String x, String y) {
            if (x.length() != y.length()) return Integer.compare(x.length(), y.length());
            return x.compareTo(y);
        }

        public void scan() {
            closeAll();
            List<String> all = Sys.listDir(root);
            if (all == null) return;
            List<String> names = new ArrayList<>();
            for (String hw : all) {
                if (names.size() == 64) break;
                names.add(hw.length() > 15 ? hw.substring(0, 15) : hw);
            }
            // hwmonN in numeric order, so the list order is stable
            names.sort(Hwmon::cmpName);
            for (String n : names) scanChip(n);
        }

        private static boolean fileLt(String a, String b) {
            long[] fa = hwmonFile(a), fb = hwmonFile(b);
            if (fa[0] != fb[0]) return fa[0] < fb[0];
            if (fa[1] != fb[1]) return fa[1] < fb[1];
            return a.endsWith("_input") && !b.endsWith("_input");
        }

        private void scanChip(String hw) {
            String chipRaw = Parse.readSmall(root + "/" + hw + "/name", 64);
            if (chipRaw == null) return;
            String chip = chipRaw;
            String group = chipGroup(chip);
            // a drive's sensors are named after the drive (nvme0, sda)
            if (chip.equals("nvme")) {
                String t = Parse.readlink(root + "/" + hw + "/device", 256);
                if (t != null) {
                    String base = t.substring(t.lastIndexOf('/') + 1);
                    if (base.startsWith("nvme")) chip = base.length() > 64 ? base.substring(0, 64) : base;
                }
            } else if (chip.equals("drivetemp")) {
                List<String> bl = Sys.listDir(root + "/" + hw + "/device/block");
                if (bl != null && !bl.isEmpty()) {
                    String disk = bl.get(0);
                    chip = disk.length() > 64 ? disk.substring(0, 64) : disk;
                }
            }
            String dir = root + "/" + hw;
            List<String> files = new ArrayList<>();
            List<String> ents = Sys.listDir(dir);
            if (ents != null) {
                for (String f : ents) {
                    if (files.size() == 128 || f.length() >= 24 || hwmonFile(f) == null) continue;
                    files.add(f);
                }
            }
            files.sort((a, b) -> fileLt(a, b) ? -1 : (fileLt(b, a) ? 1 : 0));
            for (int fi = 0; fi < files.size(); fi++) {
                String f = files.get(fi);
                long[] hf = hwmonFile(f);
                int kind = (int) hf[0];
                long n = hf[1];
                // power: skip *_average when *_input of the same sensor exists
                if (kind == POWER && f.endsWith("_average") && fi > 0) {
                    long[] pf = hwmonFile(files.get(fi - 1));
                    if (pf != null && pf[0] == POWER && pf[1] == n) continue;
                }
                int fd = Parse.openRead(dir + "/" + f);
                if (fd < 0) continue;
                Item item = new Item();
                item.fd = fd;
                item.kind = kind;
                if (kind == FAN && !group.equals("gpu")) item.group = "fans";
                else item.group = switch (kind) {
                    case IN -> group.equals("gpu") ? group : "voltage";
                    case CURR -> group.equals("gpu") ? group : "current";
                    default -> group;
                };
                item.board = group.equals("board") && kind == TEMP;
                item.slow = group.equals("drives");
                item.stored = item.board || (kind == FAN && item.group.equals("fans"));
                String pre = KIND_PREFIX[kind];
                String lab = Parse.readSmall(dir + "/" + pre + n + "_label", 64);
                String text;
                if (lab != null) {
                    if (!lab.isEmpty()) {
                        String t = chip + " " + lab;
                        text = t.length() > 64 ? chip : t;
                    } else text = chip;
                } else {
                    String t = chip + " " + pre + n;
                    text = t.length() > 64 ? chip : t;
                }
                item.label = Sys.utf8Prefix(text, 64);
                double div = KIND_DIV[kind];
                String maxName = switch (kind) {
                    case TEMP -> "crit";
                    case POWER -> "cap";
                    default -> "max";
                };
                String ms = Parse.readSmall(dir + "/" + pre + n + "_" + maxName, 32);
                if (ms != null) {
                    Double m = Sys.parseFloat(ms);
                    if (m != null && m > 0) item.max = m / div;
                }
                items.add(item);
            }
        }

        /** Read every item for the panel (scan first if needed), at most every 2 s; drives every 10 s. */
        public void refreshAll(long nowNs) {
            if (scanNs == 0) {
                scan();
                scanNs = nowNs;
            }
            if (readNs != 0 && nowNs - readNs < 2_000_000_000L) return;
            readNs = nowNs;
            boolean slow = slowNs == 0 || nowNs - slowNs >= 10_000_000_000L;
            if (slow) slowNs = nowNs;
            for (Item it : items) {
                if (it.slow && !slow && it.hasValue) continue;
                readItem(it);
            }
        }

        /** Read only the items kept as series (board temperatures, fans). */
        public void refreshStored(long nowNs) {
            for (Item it : items) if (it.stored) readItem(it);
        }

        /** Value of item i, NaN when absent. */
        public double valueAt(int i) {
            if (i >= items.size()) return Double.NaN;
            Item it = items.get(i);
            return it.hasValue ? it.value : Double.NaN;
        }

        private static void readItem(Item it) {
            // a sysfs attribute is one show(): a single read gets all of it
            String s = Parse.preadOnce(it.fd, 32);
            if (s == null) {
                it.value = Double.NaN;
                it.hasValue = false;
                return;
            }
            Double x = Sys.parseFloat(Sys.trim(s, " \n"));
            if (x == null) {
                it.value = Double.NaN;
                it.hasValue = false;
                return;
            }
            double v = x / KIND_DIV[it.kind];
            it.hasValue = plausible(it.kind, v);
            it.value = it.hasValue ? v : Double.NaN;
        }

        public void write(Codec.Buf out) {
            for (Item it : items) writeRow(out, it.group, it.label, KIND_UNIT[it.kind], it.hasValue ? it.value : Double.NaN, it.max);
        }

        /** Hottest motherboard temperature (t.board), NaN when none. */
        public double boardMax() {
            double m = Double.NaN;
            for (Item it : items) {
                if (!it.board || !it.hasValue) continue;
                m = Double.isNaN(m) ? it.value : Math.max(m, it.value);
            }
            return m;
        }
    }

    /** Linux batteries: the first power_supply of type Battery (uevent), or null. */
    public static Battery linuxBattery(int bufLen) {
        List<String> names = Sys.listDir("/sys/class/power_supply");
        if (names == null) return null;
        for (String name : names) {
            String ty = Parse.readSmall("/sys/class/power_supply/" + name + "/type", 32);
            if (ty == null || !ty.equals("Battery")) continue;
            int fd = Parse.openRead("/sys/class/power_supply/" + name + "/uevent");
            if (fd < 0) continue;
            try {
                String text = Parse.preadAll(fd, bufLen);
                if (text == null) continue;
                Battery b = parseUevent(text);
                if (!Double.isNaN(b.pct) || !b.state.isEmpty()) return b;
            } finally {
                Parse.close(fd);
            }
        }
        return null;
    }

    // ---------------------------------------------------------------- macOS SMC keys

    public record SmcGroup(String group, String what) {}

    /** Group and descriptive label prefix of an Apple Silicon SMC key, or null. */
    public static SmcGroup smcGroup(String key) {
        if (key.length() != 4) return null;
        char k1 = key.charAt(1);
        switch (key.charAt(0)) {
            case 'T': {
                if (key.substring(2).equals("0P") && k1 == 's') return new SmcGroup("other", "Palm rest");
                return switch (k1) {
                    case 'p' -> new SmcGroup("cpu", "P-core");
                    case 'e' -> new SmcGroup("cpu", "E-core");
                    case 'C' -> new SmcGroup("cpu", "CPU");
                    case 'g', 'G' -> new SmcGroup("gpu", "GPU");
                    case 'm' -> new SmcGroup("memory", "Memory");
                    case 's', 'S' -> new SmcGroup("soc", "SoC");
                    case 'B' -> new SmcGroup("battery", "Battery");
                    case 'H' -> new SmcGroup("drives", "SSD");
                    case 'a' -> new SmcGroup("other", "Airflow");
                    case 'W' -> new SmcGroup("other", "Wi-Fi");
                    default -> new SmcGroup("other", "");
                };
            }
            case 'P':
                return new SmcGroup("power", smcPowerName(key));
            case 'V':
                return new SmcGroup("voltage", key.equals("VD0R") ? "DC in" : "");
            case 'I':
                return new SmcGroup("current", key.equals("ID0R") ? "DC in" : "");
            default:
                return null;
        }
    }

    private static final String[][] SMC_POWER = {{"PSTR", "System total"}, {"PDTR", "DC in"}, {"PPBR", "Battery"}, {"PDBR", "Display"}, {"PBwo", "Display"}};

    private static String smcPowerName(String key) {
        for (String[] n : SMC_POWER) if (n[0].equals(key)) return n[1];
        return "";
    }
}
