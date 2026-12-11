package vitals;

import java.util.List;
import java.util.function.Function;

/** Whole-machine ("wall") power from recorded series (energy.zig). */
public final class Energy {
    private Energy() {}

    public enum Method { PLUG, SYSTEM, ESTIMATE }

    public record Wall(double w, Method method) {}

    public record Params(double baselineWatts, double psuEfficiency) {
        public static Params defaults() { return new Params(30, 0.9); }
    }

    /** look(name) gives the real value of a series or null; names lists those present. */
    public static Wall wall(Function<String, Double> look, List<String> names, Params p) {
        Double w = look.apply("p.wall");
        if (w != null) return new Wall(w, Method.PLUG);
        w = look.apply("p.sys");
        if (w != null) return new Wall(w, Method.SYSTEM);
        Double parts = null;
        Double apu = look.apply("p.apu");
        Double cpu;
        if (apu != null) {
            parts = apu;
        } else if ((cpu = look.apply("p.cpu")) != null) {
            parts = cpu + or0(look.apply("p.gpu")) + or0(look.apply("p.ane")) + or0(look.apply("p.dram"));
        } else {
            Double pkg = look.apply("p.pkg");
            if (pkg != null) parts = pkg;
            for (String n : names) {
                if (!isGpuPower(n)) continue;
                Double g = look.apply(n);
                if (g != null) parts = (parts == null ? 0 : parts) + g;
            }
        }
        if (parts == null) return null;
        return new Wall((parts + p.baselineWatts()) / Math.max(p.psuEfficiency(), 0.1), Method.ESTIMATE);
    }

    private static double or0(Double d) { return d == null ? 0 : d; }

    /** gN.pw (NVIDIA) and aN.pw (discrete AMD). */
    public static boolean isGpuPower(String n) {
        if (n.length() < 5 || !(n.charAt(0) == 'g' || n.charAt(0) == 'a') || !(n.charAt(1) >= '0' && n.charAt(1) <= '9')) return false;
        return n.endsWith(".pw");
    }

    static final String[] FIXED = {"p.wall", "p.sys", "p.apu", "p.cpu", "p.gpu", "p.ane", "p.dram", "p.pkg"};

    /** The series wall() may read, for a query. */
    public static void inputs(List<String> names, List<String> out) {
        for (String n : names) {
            boolean want = isGpuPower(n);
            for (String f : FIXED) want = want || n.equals(f);
            if (want) out.add(n);
        }
    }

    public static String methodText(Method m) {
        return switch (m) {
            case PLUG -> "measured at the wall (smart plug)";
            case SYSTEM -> "whole machine (battery controller)";
            case ESTIMATE -> "estimated: (measured parts + baseline) / PSU efficiency";
        };
    }
}
