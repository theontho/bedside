package vitals;

import java.util.ArrayList;
import java.util.Arrays;
import java.util.HashMap;
import java.util.List;

/** Series registry, samples and naming conventions (series.zig). */
public final class Series {
    private Series() {}

    public static final long MISSING = Codec.MISSING;

    /** A registered series: byte-string name and scale (u32 held in a long). */
    public record Def(String name, long scale) {}

    public static final class Registry {
        public final List<Def> list = new ArrayList<>();
        private final HashMap<String, Integer> index = new HashMap<>();
        /** Bumped (wrapping u32) whenever a series is added. */
        public int generation = 0;

        public int count() { return list.size(); }

        /** Id of `name`, or -1. */
        public int find(String name) {
            Integer i = index.get(name);
            return i == null ? -1 : i;
        }

        /** Id for `name`, adding it when new. */
        public int add(String name, long scale) {
            Integer i = index.get(name);
            if (i != null) return i;
            list.add(new Def(name, scale));
            index.put(name, list.size() - 1);
            generation++;
            return list.size() - 1;
        }

        /** addFmt: Zig formats into a 128-byte buffer (NameTooLong beyond). */
        public int addFmt(long scale, String name) {
            if (name.length() > 128) throw new VErr("NameTooLong");
            return add(name, scale);
        }

        public Def get(int id) { return list.get(id); }
    }

    /** One value per registry id (MISSING when not measured). */
    public static final class Sample {
        public long t;
        public long[] vals = new long[0];
        public int n;

        public void reset(int count, long t) {
            if (vals.length < count) vals = new long[Math.max(count, vals.length * 2)];
            n = count;
            Arrays.fill(vals, 0, n, MISSING);
            this.t = t;
        }

        public void set(int id, long v) {
            if (id < 0) return;
            if (id >= n) {
                if (id >= vals.length) vals = Arrays.copyOf(vals, Math.max(id + 1, vals.length * 2));
                Arrays.fill(vals, n, id + 1, MISSING);
                n = id + 1;
            }
            vals[id] = v;
        }

        /** Store round(v * scale), clamped to +-2e9; non-finite values are skipped. */
        public void setF(int id, long scale, double v) {
            if (Double.isNaN(v) || Double.isInfinite(v)) return;
            set(id, (long) Sys.round(Sys.clampF(v * (double) scale, -2e9, 2e9)));
        }

        public long get(int id) {
            return id >= 0 && id < n ? vals[id] : MISSING;
        }

        public long[] values() { return Arrays.copyOf(vals, n); }
    }

    public enum Unit { PCT, MIB, KIBPS, WATTS, CELSIUS, COUNT, MHZ, LOAD, RATIO, MBYTES, RPM, NONE }

    /** Display unit inferred from a series name. */
    public static Unit unitOf(String name) {
        if (name.startsWith("p.") || name.equals("batt.w")) return Unit.WATTS;
        if (name.startsWith("fan.")) return Unit.RPM;
        if (name.startsWith("t.") || name.endsWith(".temp")) return Unit.CELSIUS;
        if (name.startsWith("n.") && (name.endsWith(".rxtot") || name.endsWith(".txtot"))) return Unit.MIB;
        if (name.equals("cpu.mhz")) return Unit.MHZ;
        if (name.startsWith("n.") || (name.startsWith("d.") && (name.endsWith(".r") || name.endsWith(".w")))) return Unit.KIBPS;
        if (name.startsWith("d.") && name.endsWith(".u")) return Unit.PCT;
        if (name.startsWith("mem.") || name.startsWith("swap.used") || name.startsWith("swap.total") || name.startsWith("zram.") || name.equals("arc.size")) return Unit.MIB;
        if (name.startsWith("g") && (name.endsWith(".mem") || name.endsWith(".memt"))) return Unit.MIB;
        if (name.startsWith("g") && (name.endsWith(".pw") || name.endsWith(".pl"))) return Unit.WATTS;
        if (name.startsWith("g") && name.endsWith(".t")) return Unit.CELSIUS;
        if (name.startsWith("g") && (name.endsWith(".sm") || name.endsWith(".mclk"))) return Unit.MHZ;
        if (name.equals("load1") || name.equals("load5") || name.equals("load15")) return Unit.LOAD;
        if (name.startsWith("cpu") || name.startsWith("c.") || name.startsWith("psi.") || name.equals("arc.hit") || name.endsWith(".u") || name.endsWith(".mu") || name.equals("batt")) return Unit.PCT;
        return Unit.COUNT;
    }

    public static String unitSuffix(Unit u) {
        return switch (u) {
            case PCT -> "%";
            case MIB -> "MiB";
            case KIBPS -> "KiB/s";
            case WATTS -> "W";
            case CELSIUS -> "C";
            case MHZ -> "MHz";
            case MBYTES -> "MB";
            case RPM -> "rpm";
            default -> "";
        };
    }

    /** Default "% time at or above" threshold for summary, or NaN. */
    public static double defaultThreshold(String name) {
        if (name.equals("cpu")) return 90;
        if (name.equals("t.cpu")) return 85;
        if (name.startsWith("g") && name.endsWith(".t")) return 80;
        if (name.startsWith("g") && name.endsWith(".u")) return 90;
        if (name.startsWith("psi.mem")) return 10;
        if (name.startsWith("psi.io")) return 20;
        if (name.startsWith("d.") && name.endsWith(".u")) return 90;
        return Double.NaN;
    }
}
